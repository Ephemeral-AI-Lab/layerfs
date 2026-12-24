//! Owner-job evaluation: current local rows over supplied immutable base facts.
use crate::facts::ContentFact;
use crate::{BaseFacts, BaseView, Need, Refusal, Time, WorkspaceError, WorkspaceResult};
use layerfs_content::filesystem::PathName;
use layerfs_content::ContentError;
use layerfs_overlay::{
    Inode, InodeKind, KernelMount, NameLayers, Overlay, OverlayError, SourceRows,
};

/// One evaluation inside a single owner job. Every answer comes from rows read
/// in this job or from base facts that cannot change while the source is owned.
/// A missing fact is recorded as a need; nothing is published in that round.
pub(crate) struct Eval<'a> {
    pub rows: SourceRows<'a>,
    pub facts: &'a BaseFacts,
    /// The job's own base read from memory only: it answers what `facts`
    /// lacks where it is asked, without another round. What memory does not
    /// hold is a need.
    pub resident: Option<&'a BaseView>,
    /// The base inode of the name `resident` answered last.
    pub named: Option<Inode>,
    pub root: u64,
    pub open_serial: Option<u64>,
    /// The kernel connection whose retained parent index this job may read.
    pub kernel: Option<(&'a Overlay, KernelMount)>,
    pub needs: Vec<Need>,
}
pub(crate) fn refuse<T>(refusal: Refusal) -> WorkspaceResult<T> {
    Err(WorkspaceError::Refused(refusal))
}
impl Eval<'_> {
    fn need(&mut self, need: Need) {
        if !self.needs.contains(&need) {
            self.needs.push(need);
        }
    }
    /// Outer None: undecided this round. Inner None: no such inode anywhere.
    pub fn inode(&mut self, serial: u64) -> WorkspaceResult<Option<Option<Inode>>> {
        if let Some(row) = self.rows.inode(serial)? {
            return Ok(Some(Some(row)));
        }
        if let Some(fact) = self.facts.inode(serial) {
            return Ok(Some(fact.clone()));
        }
        if let Some(named) = self.named.take_if(|named| named.serial == serial) {
            return Ok(Some(Some(named)));
        }
        if let Some(Ok(fact)) = self.resident.map(|base| base.base_inode(serial)) {
            return Ok(Some(fact));
        }
        self.need(Need::Inode(serial));
        Ok(None)
    }
    /// A removed inode keeps a row with no references; the root has none by
    /// canonical grammar and cannot be removed.
    pub fn alive(&self, inode: &Inode) -> bool {
        inode.nlink != 0 || inode.serial == self.root
    }
    /// The base regular file's content root and length. Outer None: this
    /// round has not read it; inner None: the base holds no such file.
    pub fn content(&mut self, serial: u64) -> Option<ContentFact> {
        match self.facts.content(serial) {
            Some(fact) => Some(*fact),
            None => {
                self.need(Need::Content(serial));
                None
            }
        }
    }
    /// An existing, still-referenced inode or the Missing refusal.
    pub fn existing(&mut self, serial: u64) -> WorkspaceResult<Option<Inode>> {
        match self.inode(serial)? {
            None => Ok(None),
            Some(Some(inode)) if self.alive(&inode) => Ok(Some(inode)),
            Some(_) => refuse(Refusal::Missing),
        }
    }
    pub fn directory(&mut self, serial: u64) -> WorkspaceResult<Option<Inode>> {
        match self.existing(serial)? {
            Some(inode) if inode.kind != InodeKind::Directory => refuse(Refusal::NotDirectory),
            other => Ok(other),
        }
    }
    pub fn layers(&self, parent: u64, name: &PathName) -> WorkspaceResult<NameLayers> {
        Ok(self.rows.name(parent, name.as_bytes())?)
    }
    /// The base binding, consulted only where no local row decides. `parent`
    /// None means its local row is absent, so it can only be a base directory.
    fn base_name(
        &mut self,
        serial: u64,
        parent: Option<&Inode>,
        name: &PathName,
    ) -> Option<Option<u64>> {
        if parent.is_some_and(|inode| self.rows.source().created_above(inode.born)) {
            return Some(None);
        }
        if let Some(fact) = self.facts.name(serial, name) {
            return Some(fact);
        }
        if let Some(Ok(named)) = self.resident.map(|base| base.base_binding(serial, name)) {
            self.named = named;
            return Some(self.named.as_ref().map(|named| named.serial));
        }
        self.need(Need::Name(serial, name.clone()));
        None
    }
    /// Current view binding of one name.
    pub fn bound(
        &mut self,
        serial: u64,
        parent: Option<&Inode>,
        name: &PathName,
        layers: NameLayers,
    ) -> Option<Option<u64>> {
        match layers.active.or(layers.lower) {
            Some(row) => Some(row),
            None => self.base_name(serial, parent, name),
        }
    }
    /// The base fact a removal publishes. A lower local row decides instead of
    /// it, so no base demand is made when one exists.
    pub fn inherited(
        &mut self,
        serial: u64,
        parent: Option<&Inode>,
        name: &PathName,
        layers: NameLayers,
    ) -> Option<bool> {
        if let Some(inherited) = layers.active_inherited {
            return Some(inherited);
        }
        if let Some(lower) = layers.lower {
            return Some(lower.is_some());
        }
        self.base_name(serial, parent, name)
            .map(|base| base.is_some())
    }
    /// The inode a visible name binds; a binding without an inode is corrupt.
    pub fn target(&mut self, serial: u64) -> WorkspaceResult<Option<Inode>> {
        match self.inode(serial)? {
            None => Ok(None),
            Some(Some(inode)) => Ok(Some(inode)),
            Some(None) => Err(ContentError::InvalidRecord("bound inode is absent").into()),
        }
    }
    /// The inode a kernel request names by its serial alone: GETATTR, OPEN,
    /// READLINK, OPENDIR and a LOOKUP's directory. The kernel learned the
    /// serial from an earlier view. With no local row and no base inode, an
    /// install has dropped it (a merge rebuilt the directory or file under a
    /// fresh serial), so the kernel's handle is stale: `OverlayError::Stale`
    /// for this request alone, not corruption of the Workspace.
    pub fn held(&mut self, serial: u64) -> WorkspaceResult<Option<Inode>> {
        match self.inode(serial)? {
            None => Ok(None),
            Some(Some(inode)) => Ok(Some(inode)),
            Some(None) => Err(OverlayError::Stale.into()),
        }
    }
    /// [`Self::held`] for a directory: a removed one is Missing and another
    /// kind NotDirectory, as [`Self::directory`] answers.
    pub fn held_directory(&mut self, serial: u64) -> WorkspaceResult<Option<Inode>> {
        match self.held(serial)? {
            None => Ok(None),
            Some(inode) if !self.alive(&inode) => refuse(Refusal::Missing),
            Some(inode) if inode.kind != InodeKind::Directory => refuse(Refusal::NotDirectory),
            Some(inode) => Ok(Some(inode)),
        }
    }
}
/// The parent's final value after one entry change at `now`. `added` and
/// `removed` are the kinds of the binding the directory gains and loses, so
/// its entry count and its child-directory count move in the same row, in
/// the transaction that changes the binding. A count that would leave its
/// range is a definite error, never a clamped value.
pub(crate) fn touched(
    parent: &Inode,
    now: Time,
    added: Option<InodeKind>,
    removed: Option<InodeKind>,
) -> WorkspaceResult<Inode> {
    let moved = |count: u64, added: bool, removed: bool| {
        count
            .checked_add(u64::from(added))
            .and_then(|count| count.checked_sub(u64::from(removed)))
    };
    let directory = |kind: Option<InodeKind>| kind == Some(InodeKind::Directory);
    let entries = moved(parent.entries, added.is_some(), removed.is_some())
        .ok_or(ContentError::InvalidRecord("directory entry count"))?;
    let subdirs = moved(parent.subdirs, directory(added), directory(removed))
        .filter(|subdirs| *subdirs <= entries)
        .ok_or(ContentError::InvalidRecord("directory child count"))?;
    Ok(Inode {
        mtime_seconds: now.seconds,
        mtime_nanoseconds: now.nanoseconds,
        entries,
        subdirs,
        ..parent.clone()
    })
}
