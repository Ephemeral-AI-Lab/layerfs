//! Where the changed inodes of a Workspace are in its tree as it is now.
//!
//! The base and the overlay keep a name with its folder, and neither says
//! where an inode is bound. Names are brought from where they are known, and
//! one counts only when the tree of now binds it to that inode:
//!
//! - a changed name of this read binds its inode by itself;
//! - the kernel's own link of a folder it looked up tells the folders above a
//!   change without the Store. It may have lost its name since, or be older
//!   than a base that a merge installed, so a changed row must bind it, or
//!   else the base;
//! - the names on record in the Store are those that saved trees bound. They
//!   belong to no one tree: a rename, a merge, other Branches and other
//!   projects leave names the base does not hold. The base is asked for each,
//!   and an inode with fewer names left than its reference count has one that
//!   is not on record. They are read in parts of a bounded size, the newest
//!   first, so a Store of many projects costs a call no more than one of a few;
//! - a walk of the base finds those: it is exact, and it reads folders until
//!   it has them all. A compaction of the Store empties the record.
//!
//! A name of the base holds until a changed row takes it. A folder that lost
//! its one name was removed, and keeps the place it had, or a changed row
//! binds it elsewhere, as it does one that the base does not hold. The kernel's
//! link tells that row; without it the changed names are gone through
//! ([`Pass`]). Another folder may be at the place of one that was removed
//! ([`Places::taken`]).
use super::super::{Failure, Service};
use super::pass::{Bound, Pass};
use crate::store::StorePorts;
use layerfs_content::compare::{checked_bindings, walked_bindings, Bindings};
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::{FilesystemRootId, PathName};
use layerfs_content::{ContentError, ObjectId};
use layerfs_history::RecentBindings;
use layerfs_overlay::{DirectoryEntry, KernelLink, Standing, WorkspaceState, STANDINGS};
use layerfs_vfs::{CanonicalClient, Route, WorkspaceError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Deepest path followed: folders seen at different times can form a circle.
pub(super) const DEPTH: usize = 4096;
/// Folders a short walk of the base reads, about: a small project has no more.
const SHORT_WALK: usize = 256;
/// Parts of the record that are read for one inode at most.
const PARTS: u32 = 3;

/// The base of one read, and the folders found so far.
pub(super) struct Places<'a> {
    service: &'a Service,
    route: Route,
    ports: Arc<StorePorts>,
    pub(super) reader: Arc<CanonicalClient>,
    pub(super) tree: TreeTable,
    pub(super) folders: BTreeMap<u64, Bound>,
    /// The folders that were removed, each with the inode that a changed row
    /// binds now to the name it had.
    pub(super) gone: BTreeMap<u64, Option<u64>>,
    pass: &'a mut Pass,
}

pub(super) fn content(error: ContentError) -> Failure {
    Failure::Workspace(WorkspaceError::Service(Box::new(error)))
}

impl<'a> Places<'a> {
    /// The places under the base that `state` names.
    pub(super) fn open(
        service: &'a Service,
        route: Route,
        scope: ObjectId,
        state: &WorkspaceState,
        pass: &'a mut Pass,
    ) -> Result<Self, Failure> {
        let ports = service.store.ports(scope);
        let reader = ports.client();
        let base = ObjectId::from_bytes(&state.base_root).map_err(content)?;
        let tree = TreeTable::open(reader.as_ref(), FilesystemRootId(base)).map_err(content)?;
        Ok(Self {
            service,
            route,
            ports,
            reader,
            tree,
            folders: BTreeMap::new(),
            gone: BTreeMap::new(),
            pass,
        })
    }

    /// Takes the place of `entry`'s inode from a changed row this read holds.
    pub(super) fn bind(&mut self, entry: &DirectoryEntry) {
        if let (Some(serial), Ok(name)) = (entry.serial, PathName::from_bytes(&entry.name)) {
            self.folders.insert(serial, (entry.parent, name));
        }
    }

    /// The path of a folder found; none for one that was not.
    pub(super) fn path(&self, folder: u64) -> Option<String> {
        let mut names = Vec::new();
        let mut at = folder;
        while at != self.tree.root_serial() {
            let (parent, name) = self.folders.get(&at)?;
            names.push(name.as_str());
            if names.len() > DEPTH {
                return None;
            }
            at = *parent;
        }
        Some(names.iter().rev().fold(String::new(), |mut path, name| {
            path.push('/');
            path.push_str(name);
            path
        }))
    }

    /// The folders above `starts`, and those among them, with no place yet. One
    /// that the pass came by takes its place from there.
    fn open_above(&mut self, starts: &BTreeSet<u64>) -> BTreeSet<u64> {
        let mut open = BTreeSet::new();
        let mut passed = BTreeSet::from([self.tree.root_serial()]);
        for start in starts {
            let mut at = *start;
            while passed.insert(at) {
                if let Some((parent, _)) = self.folders.get(&at) {
                    at = *parent;
                } else if let Some(bound) = self.pass.folder(at).cloned() {
                    let folder = std::mem::replace(&mut at, bound.0);
                    self.folders.insert(folder, bound);
                } else {
                    open.insert(at);
                }
            }
        }
        open
    }

    /// Finds `folders` and every folder above them and above `inodes`, and
    /// answers the names of the base that still bind each of `inodes`.
    ///
    /// A round asks the record about the inodes whose names are missing, the
    /// kernel about the folders above them, and the base about both. The
    /// kernel mostly knows every folder, so there is one round. Of the folders
    /// it does not know, those of the base take one more for each level of the
    /// tree, and the others one pass over the changed names for all of them.
    pub(super) fn find(
        &mut self,
        inodes: &BTreeSet<u64>,
        folders: BTreeSet<u64>,
    ) -> Result<Bindings, Failure> {
        let mut names = Bindings::new();
        let mut starts = folders;
        // Folders the kernel was asked about, those there is no one left to ask
        // about, and inodes of the base that only a changed row can still bind.
        let mut asked = BTreeSet::from([self.tree.root_serial()]);
        let mut done = BTreeSet::new();
        let mut moved = BTreeSet::new();
        let mut missing = inodes.clone();
        let mut open = self.open_above(&starts);
        while !(open.is_empty() && missing.is_empty()) {
            let mut read = RecentBindings::default();
            let mut known = self.recorded(&missing, &mut read)?;
            // Most names on record are the base's, so the kernel is asked about
            // their folders in the same job.
            open.extend(known.values().flatten().map(|(parent, _)| *parent));
            open.retain(|folder| !self.folders.contains_key(folder) && asked.insert(*folder));
            let mut linked = BTreeMap::new();
            for (folder, (binding, standing)) in self.climb(&open)? {
                asked.insert(folder);
                if standing == Standing::Bound {
                    self.folders.insert(folder, binding);
                    continue;
                }
                let names = known.entry(folder).or_default();
                if !names.contains(&binding) {
                    names.push(binding.clone());
                }
                linked.insert(folder, binding);
            }
            let (mut base, mut left) =
                checked_bindings(self.reader.as_ref(), &self.tree, known).map_err(content)?;
            // A link that the base does not hold is older than the base: the
            // record is asked about its folder in the next round.
            left.retain(|inode, _| missing.contains(inode));
            base.append(&mut self.completed(left, read)?);
            for (inode, bindings) in self.standing(base, &linked)? {
                let lives = |standing: &Standing| !matches!(standing, Standing::Lost { .. });
                let removed =
                    |standing: &Standing| matches!(standing, Standing::Lost { removed: true, .. });
                let place = (bindings.iter().find(|(_, standing)| lives(standing)))
                    .or_else(|| bindings.iter().find(|(_, standing)| removed(standing)));
                match place {
                    Some((binding, standing)) => {
                        if let Standing::Lost { now, .. } = standing {
                            self.gone.insert(inode, *now);
                        }
                        let place = self.folders.entry(inode);
                        place.or_insert_with(|| binding.clone());
                    }
                    None => {
                        moved.insert(inode);
                    }
                }
                if inodes.contains(&inode) {
                    let live: Vec<Bound> = (bindings.into_iter())
                        .filter(|(_, standing)| lives(standing))
                        .map(|(binding, _)| binding)
                        .collect();
                    starts.extend(live.iter().map(|(parent, _)| *parent));
                    names.insert(inode, live);
                }
            }
            done.append(&mut missing);
            open = self.open_above(&starts);
            let unknown = (open.iter().copied())
                .filter(|folder| asked.contains(folder) && !done.contains(folder))
                .collect();
            let mut bound = self.made(&unknown)?;
            bound.extend(open.intersection(&moved));
            if !bound.is_empty() {
                self.pass.find(self.service, self.route, &bound)?;
                done.append(&mut bound);
                open = self.open_above(&starts);
            }
            open.retain(|folder| !done.contains(folder));
            missing = open.intersection(&unknown).copied().collect();
        }
        Ok(names)
    }

    /// Those of `folders` that the base does not hold.
    fn made(&self, folders: &BTreeSet<u64>) -> Result<BTreeSet<u64>, Failure> {
        if folders.is_empty() {
            return Ok(BTreeSet::new());
        }
        let serials: Vec<u64> = folders.iter().copied().collect();
        let values = (self.tree.values(self.reader.as_ref(), &serials)).map_err(content)?;
        let made = (serials.into_iter().zip(values)).filter(|(_, value)| value.is_none());
        Ok(made.map(|(folder, _)| folder).collect())
    }

    /// Every changed name that binds one of `inodes` now. The pass must have
    /// been asked for them.
    pub(super) fn changed_names_of(
        &mut self,
        inodes: &BTreeSet<u64>,
    ) -> Result<Vec<(u64, Bound)>, Failure> {
        self.pass.names(self.service, self.route, inodes)
    }

    /// Every name the base holds of the inodes in `left`, which has those that
    /// the first part of the record gave.
    ///
    /// The record keeps the names of all projects of a Store by inode number,
    /// and each project counts from one: a project that was not changed lately
    /// is behind all that were. If it is small, a short walk of the base is the
    /// quicker way. Only then older parts are read, and after the last of them
    /// a walk goes through as much of the base as it takes.
    fn completed(&self, mut left: Bindings, mut read: RecentBindings) -> Result<Bindings, Failure> {
        let mut found = Bindings::new();
        while !left.is_empty() {
            let last = read.ended() || read.parts == PARTS;
            if last || read.parts == 1 {
                let wanted = left.keys().copied().collect();
                let walked = if last {
                    // Not through the cache: a walk would empty it of the pages
                    // that the mounts use.
                    walked_bindings(self.ports.as_ref(), &self.tree, &wanted, usize::MAX)
                } else {
                    walked_bindings(self.reader.as_ref(), &self.tree, &wanted, SHORT_WALK)
                };
                let (mut walked, rest) = walked.map_err(content)?;
                found.append(&mut walked);
                left.retain(|inode, _| rest.contains(inode));
            }
            let open = left.keys().copied().collect();
            for (inode, names) in self.recorded(&open, &mut read)? {
                let known = left.entry(inode).or_default();
                known.extend(names);
                known.sort_unstable();
                known.dedup();
            }
            let (mut whole, rest) =
                checked_bindings(self.reader.as_ref(), &self.tree, left).map_err(content)?;
            found.append(&mut whole);
            left = rest;
        }
        Ok(found)
    }

    /// The names of each of `inodes` in the next part of the record.
    fn recorded(
        &self,
        inodes: &BTreeSet<u64>,
        read: &mut RecentBindings,
    ) -> Result<Bindings, Failure> {
        let inodes: Vec<u64> = inodes.iter().copied().collect();
        if inodes.is_empty() {
            return Ok(Bindings::new());
        }
        let recorded = (self.service.store)
            .published(|history| history.recent_bindings(&inodes, read))
            .map_err(|error| Failure::Workspace(WorkspaceError::Service(Box::new(error))))?;
        let names = recorded.into_iter().map(|(inode, names)| {
            let names = (names.into_iter())
                .filter_map(|on| Some((on.parent, PathName::from_bytes(&on.name).ok()?)));
            (inode, names.collect())
        });
        Ok(names.collect())
    }

    /// Where the kernel last saw `folders` and the folders above them, where
    /// a changed row binds that name or none touches it.
    fn climb(&self, folders: &BTreeSet<u64>) -> Result<BTreeMap<u64, (Bound, Standing)>, Failure> {
        let mut links = BTreeMap::new();
        let mut open: Vec<u64> = folders.iter().copied().collect();
        while !open.is_empty() {
            let window = open.split_off(open.len().saturating_sub(STANDINGS));
            let found = self.service.job(self.route, |client, route| {
                client.standings(route, Vec::new(), window)
            })?;
            for (link, standing) in found.above {
                if let Ok(name) = PathName::from_bytes(&link.name) {
                    links.insert(link.serial, ((link.parent, name), standing));
                }
            }
            open.extend((found.rest.into_iter()).filter(|folder| !links.contains_key(folder)));
        }
        Ok(links)
    }

    /// How each name of `base` stands now. The names in `linked` stood when
    /// the kernel's links were read.
    fn standing(
        &self,
        base: Bindings,
        linked: &BTreeMap<u64, Bound>,
    ) -> Result<BTreeMap<u64, Vec<(Bound, Standing)>>, Failure> {
        let mut stands: BTreeMap<u64, Vec<(Bound, Standing)>> = BTreeMap::new();
        let mut open = Vec::new();
        for (inode, bindings) in base {
            let stands = stands.entry(inode).or_default();
            for binding in bindings {
                if linked.get(&inode) == Some(&binding) {
                    stands.push((binding, Standing::Inherited));
                } else {
                    open.push((inode, binding));
                }
            }
        }
        let standings = self.stands(&open)?;
        for ((inode, binding), standing) in open.into_iter().zip(standings) {
            stands.entry(inode).or_default().push((binding, standing));
        }
        Ok(stands)
    }

    /// How each name stands now as one of the inode beside it.
    pub(super) fn stands(&self, names: &[(u64, Bound)]) -> Result<Vec<Standing>, Failure> {
        let mut stands = Vec::with_capacity(names.len());
        for window in names.chunks(STANDINGS) {
            let asked = window.iter().map(|(serial, (parent, name))| KernelLink {
                serial: *serial,
                parent: *parent,
                name: name.as_bytes().to_vec(),
            });
            let asked = asked.collect();
            let found = self.service.job(self.route, |client, route| {
                client.standings(route, asked, Vec::new())
            })?;
            stands.extend(found.bindings);
        }
        Ok(stands)
    }
}
