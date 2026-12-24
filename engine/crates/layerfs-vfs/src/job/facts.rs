//! Immutable base facts for one owned source, fetched outside the SQL owner.
use crate::{BaseStat, BaseView, SourceView, WorkspaceError, WorkspaceResult};
use layerfs_content::filesystem::{PathName, Resolved};
use layerfs_content::object::inode_leaf::InodeKind as BaseKind;
use layerfs_content::ContentError;
use layerfs_overlay::{Inode, InodeKind};

/// Facts retained for one job, not a Workspace limit. The set is a cache of
/// immutable data, so exceeding the window restarts it instead of refusing.
const FACT_WINDOW: usize = 768;

/// One base fact an owner evaluation found it could not decide without.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Need {
    Inode(u64),
    LiveLeaf(u64),
    Name(u64, PathName),
}
/// Answers about the source's immutable base root. They stay true for as long
/// as the source is owned, because install is fenced behind its release.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BaseFacts {
    inodes: Vec<(u64, Option<Inode>)>,
    live_leaf: Option<(u64, bool)>,
    directory_entries: Vec<(u64, PathName, Option<u64>)>,
}
impl BaseFacts {
    pub(crate) fn inode(&self, serial: u64) -> Option<&Option<Inode>> {
        self.inodes
            .iter()
            .find(|(key, _)| *key == serial)
            .map(|(_, value)| value)
    }
    pub(crate) fn live_leaf(&self, serial: u64) -> Option<bool> {
        self.live_leaf
            .filter(|(known, _)| *known == serial)
            .map(|(_, live)| live)
    }
    pub(crate) fn name(&self, parent: u64, name: &PathName) -> Option<Option<u64>> {
        self.directory_entries
            .iter()
            .find(|(key, bound, _)| *key == parent && bound == name)
            .map(|(_, _, value)| *value)
    }

    fn has(&self, need: &Need) -> bool {
        match need {
            Need::Inode(serial) => self.inode(*serial).is_some(),
            Need::LiveLeaf(serial) => self.live_leaf(*serial).is_some(),
            Need::Name(parent, name) => self.name(*parent, name).is_some(),
        }
    }
    fn make_room(&mut self) {
        if self.inodes.len() + self.directory_entries.len() >= FACT_WINDOW {
            self.inodes.clear();
            self.directory_entries.clear();
        }
    }
}
impl SourceView {
    /// Provider/content demand for the facts one evaluation asked for.
    pub(crate) fn supply(
        &self,
        facts: &mut BaseFacts,
        needs: &[Need],
        path: Option<&[PathName]>,
    ) -> WorkspaceResult<()> {
        self.base.supply(facts, needs, path)
    }
}
/// Base facts of one kernel request that holds no source, read outside the
/// owner for one base root. An owner visit uses them only while the
/// Workspace still has that base.
#[derive(Clone, Debug, Default)]
pub struct VisitFacts {
    root: Option<[u8; 32]>,
    facts: BaseFacts,
}
impl VisitFacts {
    /// The facts, when they were read from `root`.
    pub(crate) fn of(&self, root: [u8; 32]) -> Option<&BaseFacts> {
        (self.root == Some(root)).then_some(&self.facts)
    }

    /// Reads what an undecided visit asked for from the Workspace's current
    /// base. Facts of another base are dropped first. Needs this base already
    /// answered mean the visit did not accept them: the binding and the
    /// owner disagree about the base, and nothing is read again.
    pub fn supply(
        &mut self,
        base: &BaseView,
        needs: &[Need],
        path: Option<&[PathName]>,
    ) -> WorkspaceResult<()> {
        let root = base.identity().0.to_bytes();
        if self.root != Some(root) {
            *self = Self {
                root: Some(root),
                facts: BaseFacts::default(),
            };
        } else if needs.iter().all(|need| self.facts.has(need)) {
            return Err(WorkspaceError::BaseChanged {
                expected: root,
                actual: root,
            });
        }
        base.supply(&mut self.facts, needs, path)
    }
}
impl BaseView {
    /// A leaf's identity and namespace count are in the inode tree.
    pub(crate) fn live_leaf(&self, serial: u64) -> WorkspaceResult<bool> {
        match self.inode(serial) {
            Ok(found) => {
                Ok(found.value.kind != BaseKind::Directory && found.value.namespace_ref_count != 0)
            }
            Err(ContentError::PathNotFound) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// The base inode as a complete local value, or None when the base has no
    /// such serial. Directory entry counts come from the directory root page;
    /// child-directory counts are derived, or remembered, per content root.
    fn base_inode(&self, serial: u64) -> WorkspaceResult<Option<Inode>> {
        self.base_inode_from_stat(self.stat(serial))
    }
    fn base_inode_from_stat(
        &self,
        stat: WorkspaceResult<BaseStat>,
    ) -> WorkspaceResult<Option<Inode>> {
        let stat = match stat {
            Ok(stat) => stat,
            Err(WorkspaceError::Content(ContentError::PathNotFound)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let (kind, entries, subdirs) = match stat.value.kind {
            BaseKind::RegularFile => (InodeKind::File, 0, 0),
            BaseKind::Symlink => (InodeKind::Symlink, 0, 0),
            BaseKind::Directory => {
                let entries = self.entries(stat.value)?;
                let subdirs = self.subdirs_among(stat.value, entries)?;
                (InodeKind::Directory, entries, subdirs)
            }
        };
        Ok(Some(Inode {
            serial: stat.serial,
            kind,
            mode: u16::try_from(stat.metadata.mode)
                .map_err(|_| ContentError::InvalidRecord("portable metadata"))?,
            mtime_seconds: stat.metadata.mtime_seconds,
            mtime_nanoseconds: stat.metadata.mtime_nanoseconds,
            nlink: stat.value.namespace_ref_count,
            size: stat.logical_len,
            inherited_cutoff: stat.logical_len,
            born: 0,
            entries,
            subdirs,
        }))
    }
    fn base_child(&self, parent: u64, name: &PathName) -> WorkspaceResult<Option<Resolved>> {
        match self.child(parent, name) {
            Ok(child) => Ok(Some(child)),
            // An absent or non-directory base parent binds no such name.
            Err(ContentError::PathNotFound | ContentError::WrongLogicalRole) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
    /// Provider/content demand for the facts one evaluation asked for. A bound
    /// name also supplies its inode, and the rest of a declared destination
    /// path, so an undisturbed operation settles in two owner jobs.
    pub(crate) fn supply(
        &self,
        facts: &mut BaseFacts,
        needs: &[Need],
        path: Option<&[PathName]>,
    ) -> WorkspaceResult<()> {
        for need in needs.iter().cloned() {
            facts.make_room();
            match need {
                Need::Inode(serial) => {
                    if facts.inode(serial).is_none() {
                        facts.inodes.push((serial, self.base_inode(serial)?));
                    }
                }
                Need::LiveLeaf(serial) => {
                    facts.live_leaf = Some((serial, self.live_leaf(serial)?));
                }
                Need::Name(parent, name) => {
                    if facts.name(parent, &name).is_some() {
                        continue;
                    }
                    let child = self.base_child(parent, &name)?;
                    let rest = path.and_then(|path| {
                        path.iter()
                            .position(|step| *step == name)
                            .map(|at| &path[at + 1..])
                    });
                    facts.directory_entries.push((
                        parent,
                        name.clone(),
                        child.map(|found| found.serial),
                    ));
                    let Some(child) = child else {
                        continue;
                    };
                    let mut current = child.serial;
                    if facts.inode(current).is_none() {
                        let root = child.value.content_root;
                        match child.value.kind {
                            BaseKind::RegularFile if !self.client().remembers_length(root) => {
                                self.provide_sibling_lengths(parent, &name, child)?;
                            }
                            BaseKind::Directory if !self.client().lists_nothing(root) => {
                                self.walk_to(parent, &name, current);
                            }
                            _ => {}
                        }
                        let stat = self.stat_resolved_with_lengths(child, self.client().as_ref());
                        facts
                            .inodes
                            .push((current, self.base_inode_from_stat(stat)?));
                    }
                    for step in rest.unwrap_or(&[]) {
                        if facts.name(current, step).is_some() {
                            break;
                        }
                        facts.make_room();
                        let next = self.base_child(current, step)?.map(|found| found.serial);
                        facts.directory_entries.push((current, step.clone(), next));
                        match next {
                            Some(next) => current = next,
                            None => break,
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
