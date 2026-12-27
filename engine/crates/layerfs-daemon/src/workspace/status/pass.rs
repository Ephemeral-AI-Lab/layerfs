//! The folders that changed names bind, from one pass over those names.
//!
//! The overlay keeps a changed name by its folder and has no index by the inode
//! it binds. A folder made since the base, or one that was moved, is found by
//! the kernel's link, and without one only by going through the changed names.
//! One call does that once at most, whatever the depth of the tree: the
//! overlay knows which names bind a folder that matters
//! ([`changed_folders`](layerfs_overlay::Overlay::changed_folders)), and this
//! keeps them. The pass goes as far as the folders asked for take it and goes
//! on from there when more are.
//!
//! The names are in the order of their folders' inodes, whose numbers grow as
//! they are made. A folder made in its place is in one that was made shortly
//! before it, so the pass goes up to there. One that is not found by then was
//! moved, mostly into one of the last: a tree that was unpacked aside, say. So
//! the pass goes on from the other end, and from then on at the nearer one.
use super::super::{Failure, Service};
use layerfs_content::filesystem::PathName;
use layerfs_overlay::{Generation, NameRow, WorkspaceState};
use layerfs_vfs::Route;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// One binding: the folder that holds it, and its name there.
pub(super) type Bound = (u64, PathName);

/// Folders one pass keeps the name of, about 80 bytes each. In a Workspace with
/// more changed folders than that a further pass looks for those that were left
/// out and are asked for, and keeps no other. It goes down only: the folder
/// above one that was made in its place comes later then, and is found as well.
const KEPT: usize = 1 << 15;

/// A pass over the changed names, as far as it came.
#[derive(Default)]
pub(super) struct Pass {
    /// The generations it reads: the active one, down to the installed one.
    window: Option<(Generation, i64)>,
    folders: BTreeMap<u64, Bound>,
    /// Inodes whose changed names it keeps too, and those names.
    asked: BTreeSet<u64>,
    names: BTreeSet<(u64, Bound)>,
    /// The folders that a further pass is for, and those above them that it
    /// came to know on its way.
    only: BTreeSet<u64>,
    above: BTreeSet<u64>,
    /// Where it came to from the first name up, and from the last one down.
    ends: [Option<NameRow>; 2],
    ended: bool,
    /// Whether a name was left out because [`KEPT`] were there.
    dropped: bool,
}

impl Pass {
    /// Makes the pass one for `state` that keeps the names of `asked` too. What
    /// it has already serves the next page of the same call, while the same
    /// generations hold the changes.
    pub(super) fn for_read(&mut self, state: &WorkspaceState, asked: BTreeSet<u64>) {
        let window = Some((state.active, state.installed));
        if self.window != window || !asked.is_subset(&self.asked) {
            *self = Self {
                window,
                asked,
                ..Self::default()
            };
        }
    }

    /// The changed name that binds `folder`, when the pass came by it.
    pub(super) fn folder(&self, folder: u64) -> Option<&Bound> {
        self.folders.get(&folder)
    }

    /// Goes on until it has the names of all `folders`, or to the end.
    pub(super) fn find(
        &mut self,
        service: &Service,
        route: Route,
        folders: &BTreeSet<u64>,
    ) -> Result<(), Failure> {
        while let Some(missing) = folders.iter().rfind(|at| !self.folders.contains_key(at)) {
            if self.ended {
                if !self.dropped || folders.is_subset(&self.only) {
                    break;
                }
                *self = Self {
                    window: self.window,
                    asked: std::mem::take(&mut self.asked),
                    only: folders.clone(),
                    ..Self::default()
                };
            }
            let down = !self.only.is_empty() || self.nearer_down(*missing);
            self.step(service, route, down)?;
        }
        Ok(())
    }

    /// Whether the name of `folder` is looked for from the last name down.
    fn nearer_down(&self, folder: u64) -> bool {
        let [up, down] = (self.ends.each_ref()).map(|end| end.as_ref().map(NameRow::parent));
        let up = up.unwrap_or(0);
        up > folder || down.is_some_and(|down| down.abs_diff(folder) < folder - up)
    }

    /// Every changed name of the inodes in `of`, which the pass was asked for.
    pub(super) fn names(
        &mut self,
        service: &Service,
        route: Route,
        of: &BTreeSet<u64>,
    ) -> Result<Vec<(u64, Bound)>, Failure> {
        while !self.ended {
            self.step(service, route, false)?;
        }
        let names = self.names.iter().filter(|(inode, _)| of.contains(inode));
        Ok(names.cloned().collect())
    }

    /// One window, at the end that goes `down` or at the other.
    fn step(&mut self, service: &Service, route: Route, down: bool) -> Result<(), Failure> {
        let wanted = Arc::new(&self.asked | &self.only);
        let from = self.ends[usize::from(down)].take();
        let window = service.job(route, |client, route| {
            client.changed_folders(route, from, down, wanted)
        })?;
        for link in window.names {
            let Ok(name) = PathName::from_bytes(&link.name) else {
                continue;
            };
            let bound = (link.parent, name);
            if self.asked.contains(&link.serial) {
                self.names.insert((link.serial, bound.clone()));
            }
            let further = !self.only.is_empty();
            if further && (self.only.contains(&link.serial) || self.above.contains(&link.serial)) {
                self.above.insert(link.parent);
                self.folders.insert(link.serial, bound);
            } else if !further && self.folders.len() < KEPT {
                self.folders.insert(link.serial, bound);
            } else {
                self.dropped = true;
            }
        }
        self.ended = window.next.is_none();
        self.ends[usize::from(down)] = window.next;
        if let [Some(up), Some(down)] = &self.ends {
            self.ended |= up >= down;
        }
        Ok(())
    }
}
