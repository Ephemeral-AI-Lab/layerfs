//! Paths named on demand (#355 M1), the subtrees a kept folder brings back,
//! and the directories the writing pass over `from`'s changes does not visit.
//! Where each folder ends is settled in [`super::settle`].

use std::collections::BTreeSet;
use std::rc::Rc;

use super::names::{Listing, Mode, PathSlot};
use super::settle::Place;
use super::walk::{built, is_directory, listing, Ctx};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::entries::{join, list_directory, locate, locate_all};
use crate::merge::decide::entries::{BASE, THEIRS};
use crate::merge::plan::rows::ChangeWriter;
use crate::merge::plan::spill::{
    first, pair, single, Run, Spill, SpillStack, BOUND, DONE, DROP, EXTRA, LOST, MOVED, PATH,
    REVIVE, REVIVE_ALL, TARGET,
};
use crate::object::inode_leaf::{InodeKind, InodeValue};
use crate::object::ObjectId;

/// Paths one merge keeps named in memory before its records take them.
const NAMED_PATHS: usize = 4096;

/// Multi-linked inodes whose full hard-link path lists are cached in memory.
const MULTI_PATHS: usize = 1024;

/// Children whose values are read together.
const CHILDREN: usize = 256;

/// Every key of one record kind, a window at a time.
pub(super) fn each_key(
    spill: &Spill<'_>,
    kind: u32,
    mut each: impl FnMut([u8; 32]) -> ContentResult<()>,
) -> ContentResult<()> {
    let mut after = None;
    loop {
        let keys = spill.keys_after(kind, after)?;
        let Some(last) = keys.last().copied() else {
            return Ok(());
        };
        for key in keys {
            each(key)?;
        }
        after = Some(last);
    }
}

/// The first number of every key of one record kind, each once.
pub(super) fn each_serial(
    spill: &Spill<'_>,
    kind: u32,
    mut each: impl FnMut(u64) -> ContentResult<()>,
) -> ContentResult<()> {
    let mut last = None;
    each_key(spill, kind, |key| {
        let serial = first(&key);
        if last.replace(serial) == Some(serial) {
            return Ok(());
        }
        each(serial)
    })
}

impl Ctx<'_, '_> {
    /// The path of `serial` on one side: a folder's from the base's when it did
    /// not move, else from recorded bindings, else the breadth-first walk.
    pub(super) fn path(&mut self, side: usize, serial: u64) -> ContentResult<String> {
        let tree = self.resolver.trees[side];
        if serial == tree.root_serial() {
            return Ok("/".to_owned());
        }
        if let Some(path) = self.known_path(side, serial)? {
            return Ok(path);
        }
        let folder = is_directory(self.value(side, serial)?);
        let mut path = match folder {
            true => self.unmoved(side, serial)?,
            false => None,
        };
        let wanted = BTreeSet::from([serial]);
        if let Some(hints) = self.hints.filter(|_| path.is_none()) {
            let naming = &mut self.naming;
            let named =
                crate::compare::name_from_hints(self.reader, hints, &tree, &wanted, naming)?;
            path = match named {
                Some(mut named) => named.remove(&serial),
                None if folder => None,
                None => self.unmoved(side, serial)?,
            };
        }
        if path.is_none() {
            self.hinted = false;
            path = locate(self.reader, &tree, &wanted, usize::MAX)?.remove(&serial);
        }
        let path = path.ok_or(ContentError::InvalidRecord("merge serial without a path"))?;
        self.named_path(side, serial, &path)?;
        Ok(path)
    }

    /// Every path of `serial` on `side`, in breadth-first order.
    pub(super) fn all_paths(&mut self, side: usize, serial: u64) -> ContentResult<Rc<[String]>> {
        if let Some(paths) = self.multi_paths.get(&(side, serial)) {
            return Ok(Rc::clone(paths));
        }
        let Some(value) = self.value(side, serial)? else {
            return Err(ContentError::InvalidRecord("merge serial without a path"));
        };
        if value.kind == InodeKind::Directory || value.namespace_ref_count <= 1 {
            return Ok(Rc::from([self.path(side, serial)?]));
        }
        let tree = self.resolver.trees[side];
        let mut paths = None;
        if let Some(hints) = self.hints {
            paths = crate::compare::paths_from_hints(
                self.reader,
                hints,
                &tree,
                serial,
                &mut self.naming,
            )?;
        }
        let paths = match paths {
            Some(paths) => paths,
            None => {
                self.hinted = false;
                locate_all(
                    self.reader,
                    &tree,
                    serial,
                    value.namespace_ref_count,
                    usize::MAX,
                )?
            }
        };
        let first = paths
            .first()
            .ok_or(ContentError::InvalidRecord("merge serial without a path"))?;
        self.named_path(side, serial, first)?;
        let paths: Rc<[String]> = Rc::from(paths);
        if self.multi_paths.len() >= MULTI_PATHS {
            self.multi_paths.clear();
        }
        self.multi_paths.insert((side, serial), Rc::clone(&paths));
        Ok(paths)
    }

    /// The path used to decide `serial` on `side`: when `/.lww` rules exist and
    /// `serial` has multiple hard links, every link is checked and the
    /// highest-precedence matching path wins; otherwise the first BFS path.
    pub(super) fn decision_path(&mut self, side: usize, serial: u64) -> ContentResult<String> {
        if self.decider.rules.is_empty()
            || self
                .value(side, serial)?
                .is_none_or(|v| v.kind == InodeKind::Directory || v.namespace_ref_count <= 1)
        {
            return self.path(side, serial);
        }
        let paths = self.all_paths(side, serial)?;
        if let Some((matched, _)) = self.decider.rules.matching_any(&paths) {
            return Ok(matched.to_owned());
        }
        Ok(paths[0].clone())
    }

    /// Like [`Self::decision_path`], returning `fallback` when no hard link
    /// matches `/.lww` (or the inode is not multi-linked).
    pub(super) fn rule_path(
        &mut self,
        side: usize,
        serial: u64,
        fallback: &str,
    ) -> ContentResult<String> {
        if self.decider.rules.is_empty()
            || self
                .value(side, serial)?
                .is_none_or(|v| v.kind == InodeKind::Directory || v.namespace_ref_count <= 1)
        {
            return Ok(fallback.to_owned());
        }
        let paths = self.all_paths(side, serial)?;
        if let Some((matched, _)) = self.decider.rules.matching_any(&paths) {
            return Ok(matched.to_owned());
        }
        Ok(fallback.to_owned())
    }

    /// The path of `serial` on one side, when this merge named it before.
    fn known_path(&mut self, side: usize, serial: u64) -> ContentResult<Option<String>> {
        if let Some(path) = self.paths.get(&(side, serial)) {
            return Ok(Some(path.clone()));
        }
        let Some(bytes) = self.spill.get(PATH, pair(side as u64, serial))? else {
            return Ok(None);
        };
        let path =
            String::from_utf8(bytes).map_err(|_| ContentError::InvalidRecord("merge path"))?;
        self.named_path(side, serial, &path)?;
        Ok(Some(path))
    }

    /// The path of an entry `side` holds in the folder and at the name the base
    /// does. Recorded bindings name the base's entries, but not those of a
    /// tree no Commit saved, such as a Workspace's.
    fn unmoved(&mut self, side: usize, serial: u64) -> ContentResult<Option<String>> {
        if side == BASE || self.hints.is_none() {
            return Ok(None);
        }
        let mut names = Vec::new();
        let mut at = serial;
        let above = loop {
            let Some((parent, name)) = self.base_place(side, at)? else {
                return Ok(None);
            };
            names.push(name);
            at = parent;
            if at == self.resolver.trees[side].root_serial() {
                break "/".to_owned();
            }
            if let Some(path) = self.known_path(side, at)? {
                break path;
            }
        };
        let path = names
            .iter()
            .rev()
            .fold(above, |path, name| join(&path, name));
        Ok(Some(path))
    }

    /// Where the base binds `serial`, when `side` binds it there too.
    pub(super) fn base_place(
        &mut self,
        side: usize,
        serial: u64,
    ) -> ContentResult<Option<(u64, PathName)>> {
        if self.value(BASE, serial)?.is_none() {
            return Ok(None);
        }
        let (parent, name) = self.bound_at(BASE, serial)?;
        let there = self.name_in(side, parent, &name)? == Some(serial);
        Ok(there.then_some((parent, name)))
    }

    /// Keeps the path of `serial` on one side, once it is known: naming one
    /// asks the Store, and a large merge comes back to a path in each step.
    pub(super) fn named_path(&mut self, side: usize, serial: u64, path: &str) -> ContentResult<()> {
        if self.paths.len() >= NAMED_PATHS {
            for ((side, serial), path) in std::mem::take(&mut self.paths) {
                let key = pair(side as u64, serial);
                if self.spill.get(PATH, key)?.is_none() {
                    self.spill.insert(PATH, key, path.into_bytes())?;
                }
            }
        }
        self.paths.insert((side, serial), path.to_owned());
        Ok(())
    }

    /// The serial `side` binds at `path`.
    pub(super) fn at(&mut self, side: usize, path: &str) -> ContentResult<u64> {
        Ok(self
            .resolver
            .entry(side, path)?
            .ok_or(ContentError::InvalidRecord("merge parent without an entry"))?
            .serial)
    }

    /// Marks every serial below a resurrected directory that `into` lacks.
    pub(super) fn resurrect_below(&mut self, root: ObjectId) -> ContentResult<()> {
        let spill = self.spill;
        let mut stack = SpillStack::new(spill);
        stack.push(spill, root.as_bytes().to_vec())?;
        while let Some(bytes) = stack.pop(spill)? {
            let root = ObjectId::from_bytes(&bytes)?;
            let mut children = Vec::new();
            list_directory(self.reader, root, |_, child| {
                children.push(child);
                Ok(true)
            })?;
            for batch in children.chunks(CHILDREN) {
                let into = self.values(self.into, batch)?;
                let base = self.values(BASE, batch)?;
                let from = self.values(self.from, batch)?;
                for (((child, i), b), f) in batch.iter().zip(into).zip(base).zip(from) {
                    if i.is_some()
                        || b.is_none()
                        || spill.get(REVIVE_ALL, single(*child))?.is_some()
                    {
                        continue;
                    }
                    spill.insert(REVIVE_ALL, single(*child), Vec::new())?;
                    if let Some(listing) = listing(f) {
                        stack.push(spill, listing.as_bytes().to_vec())?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Leaves a file new on `from` unbound where the merge lost a binding of
    /// it: once every link `from` gave it is lost. Until then a name the merge
    /// keeps still binds it, with its value.
    pub(super) fn drop_new(&mut self, serial: u64) -> ContentResult<()> {
        if self.spill.get(DROP, single(serial))?.is_some()
            || !self.unlinked(serial, self.value(self.from, serial)?)?
        {
            return Ok(());
        }
        self.spill.insert(DROP, single(serial), Vec::new())
    }

    /// Counts one lost binding of a serial new on `from`; true when it was
    /// the last of the links `from` gave it. Only a regular file has more
    /// than one.
    fn unlinked(&self, serial: u64, from: Option<InodeValue>) -> ContentResult<bool> {
        let links = from.map_or(1, |value| value.namespace_ref_count);
        if links <= 1 {
            return Ok(true);
        }
        let key = single(serial);
        let old = self.spill.get(LOST, key)?;
        let lost = match &old {
            Some(bytes) => u64::from_be_bytes(
                bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| ContentError::InvalidRecord("merge lost links"))?,
            ),
            None => 0,
        } + 1;
        if lost >= links {
            return Ok(true);
        }
        let count = lost.to_be_bytes().to_vec();
        match old {
            None => self.spill.insert(LOST, key, count)?,
            Some(old) => self.spill.replace(LOST, key, old, count)?,
        }
        Ok(false)
    }

    /// Where `from` moved a directory both sides hold.
    pub(super) fn moved_to(&self, serial: u64) -> ContentResult<Option<(u64, String)>> {
        let Some(bytes) = self.spill.get(MOVED, single(serial))? else {
            return Ok(None);
        };
        let (parent, name) = bytes
            .split_at_checked(8)
            .ok_or(ContentError::InvalidRecord("merge moved record"))?;
        Ok(Some((
            u64::from_be_bytes(parent.try_into().expect("eight bytes")),
            String::from_utf8(name.to_vec())
                .map_err(|_| ContentError::InvalidRecord("merge moved name"))?,
        )))
    }

    /// The path of a serial on `from` if it holds it, else on `into`.
    pub(super) fn path_anywhere(&mut self, serial: u64) -> ContentResult<String> {
        if self.value(self.from, serial)?.is_some() {
            self.path(self.from, serial)
        } else {
            self.path(self.into, serial)
        }
    }

    fn done(&self, serial: u64) -> ContentResult<bool> {
        Ok(self.spill.get(DONE, single(serial))?.is_some())
    }

    /// The header and value of a resurrected directory: every binding `from`
    /// holds in it, except a directory `into` holds elsewhere.
    pub(super) fn emit_resurrected(&mut self, serial: u64, from: InodeValue) -> ContentResult<()> {
        self.plan.fresh(serial)?;
        self.plan.value(serial, built(from)?)?;
        let mut writer = ChangeWriter::new(serial);
        let mut children = Vec::new();
        list_directory(self.reader, from.content_root, |name, child| {
            children.push((name.clone(), child));
            Ok(true)
        })?;
        for batch in children.chunks(CHILDREN) {
            let serials: Vec<u64> = batch.iter().map(|(_, child)| *child).collect();
            let into = self.values(self.into, &serials)?;
            let from = self.values(self.from, &serials)?;
            for (((name, child), i), f) in batch.iter().zip(into).zip(from) {
                let holds = match self.held(*child)? {
                    Some(place) if is_directory(f) => place == Place::From,
                    // A directory both sides hold is here when `from` moved it.
                    None if i.is_some() && is_directory(f) => {
                        self.spill.get(MOVED, single(*child))?.is_some()
                    }
                    _ => !self.absorbed(*child)?,
                };
                let binding = match self.named(serial, name)? {
                    Some(decided) => decided,
                    None => holds.then_some(*child),
                };
                if binding.is_some() {
                    self.write_name(&mut writer, name, binding)?;
                }
            }
        }
        writer.finish(self.spill, &mut self.plan.counts)?;
        self.spill.insert(DONE, single(serial), Vec::new())
    }

    /// Absorbed directories' targets, resurrected and revived serials, and
    /// directories with only added bindings; then the files among the
    /// resurrected serials that one of them binds. `whole` holds those of
    /// them `from` changed.
    pub(super) fn rest(&mut self, whole: Run) -> ContentResult<()> {
        each_serial(self.spill, TARGET, |target| {
            let Some((absorbed, base)) = self.target(target)? else {
                return Ok(());
            };
            let base = match base {
                Some(serial) => self.value(BASE, serial)?,
                None => None,
            };
            let from = self.value(self.from, absorbed)?;
            let into = self.value(self.into, target)?;
            if let (Some(f), Some(i)) = (from, into) {
                self.merged_folder(target, base, f, i)?;
            }
            let mut listing = Listing {
                target,
                base: listing(base),
                from: listing(from),
                into: listing(into),
                path: PathSlot::Name(self.into, target),
                whole: false,
            };
            self.names(&mut listing, Mode::Emit)
        })?;
        each_serial(self.spill, REVIVE_ALL, |serial| {
            let from = self.resurrected(serial)?;
            if is_directory(Some(from))
                && !self.done(serial)?
                && !self.absorbed(serial)?
                && self.revived(serial)?
            {
                self.emit_resurrected(serial, from)?;
            }
            Ok(())
        })?;
        each_serial(self.spill, REVIVE, |serial| {
            if self.done(serial)? || self.absorbed(serial)? {
                return Ok(());
            }
            let from = self.resurrected(serial)?;
            self.plan.fresh(serial)?;
            self.plan.value(serial, built(from)?)?;
            let mut listing = Listing {
                target: serial,
                base: None,
                from: None,
                into: None,
                path: PathSlot::Name(self.from, serial),
                whole: false,
            };
            self.names(&mut listing, Mode::Emit)
        })?;
        each_serial(self.spill, EXTRA, |parent| {
            if self.done(parent)? {
                return Ok(());
            }
            let mut listing = Listing {
                target: parent,
                base: None,
                from: None,
                into: listing(self.value(self.into, parent)?),
                path: PathSlot::Name(self.into, parent),
                whole: false,
            };
            self.names(&mut listing, Mode::Emit)
        })?;
        self.whole_files(whole)?;
        each_serial(self.spill, REVIVE_ALL, |serial| {
            if self.spill.get(BOUND, single(serial))?.is_none() || self.plan.valued(serial)? {
                return Ok(());
            }
            let from = self.resurrected(serial)?;
            if !is_directory(Some(from)) {
                self.plan.fresh(serial)?;
                self.plan.value(serial, from)?;
            }
            Ok(())
        })
    }

    /// The metadata of two folders merged by name into `target`, `into`'s: as
    /// of one folder both sides changed. Their times alone, which nearly always
    /// differ, change nothing.
    fn merged_folder(
        &mut self,
        target: u64,
        base: Option<InodeValue>,
        f: InodeValue,
        i: InodeValue,
    ) -> ContentResult<()> {
        let theirs = if self.into == THEIRS { i } else { f };
        let metadata_root = match base {
            Some(b) => self.merged_metadata([b, f, i], theirs, None)?,
            None => theirs.metadata_root,
        };
        let merged = InodeValue { metadata_root, ..i };
        if self.same_but_time(merged, i)? {
            return Ok(());
        }
        self.plan.value(target, merged)
    }

    fn resurrected(&self, serial: u64) -> ContentResult<InodeValue> {
        self.value(self.from, serial)?
            .ok_or(ContentError::InvalidRecord("merge resurrected serial"))
    }
}
