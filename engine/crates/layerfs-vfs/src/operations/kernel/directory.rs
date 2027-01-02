//! READDIR as owner visits that record no request source. A reading visit is
//! one read-only job: the open descriptor's fence, the position of the
//! kernel offset, and one window of current local names with their kinds.
//! Inherited names and kinds are merged inside the job when the canonical
//! cache holds them; otherwise the request merges them outside the owner
//! over one Store reader, at the base root the visit named. A reply that
//! shows each entry's facts (READDIRPLUS) takes them from the same memory
//! first; what is left is read outside the owner once the reply's published
//! names are known: one batch length demand and one batch inode demand for
//! each level of the inode tree the cache does not already answer, for the
//! names that reply sends and not for the rest of the window, so those counts
//! follow the tree's depth and the reply's size and not the number of listed
//! names. What those batches
//! do not cover is per entry and unchanged here: a non-inline metadata root
//! and a symlink's target are still read once for each entry that needs them. The request then fills its
//! reply and a publishing visit records exactly the accepted names. Nothing
//! is held between the two visits or after the reply.
use crate::list::ListedNames;
use crate::{BaseView, SourceView, ViewStat, Workspace, WorkspaceError, WorkspaceResult};
use layerfs_content::filesystem::tree::inode::{lookup_many, InodeReadWork};
pub use layerfs_content::filesystem::NameBytes;
use layerfs_content::filesystem::Resolved;
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{ContentError, ObjectId};
pub use layerfs_overlay::KernelDirectoryRead;
use layerfs_overlay::{
    KernelCookieOffer, KernelDirectoryAttributeScope, KernelDirectoryCursor, KernelDirectoryPage,
    KernelMount, Overlay, OverlayError, OverlayResult, PAGE_ROWS,
};
use std::{collections::BTreeMap, collections::BTreeSet, fmt, sync::Arc};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KernelDirectoryEntry {
    pub name: NameBytes,
    pub serial: u64,
    pub kind: InodeKind,
    /// What a reply that shows this entry's facts says about it: a local
    /// entry's current row, an inherited one's immutable base inode. None
    /// until a reply that carries facts reads them outside the owner.
    pub stat: Option<ViewStat>,
}
impl KernelDirectoryEntry {
    /// A hard link may have a writer in a different folder. Leave that
    /// inode to an ordinary lookup, even on a fresh speculative listing.
    pub fn speculative_stat(&self) -> Option<&ViewStat> {
        self.stat.as_ref().filter(|stat| stat.namespace_refs == 1)
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KernelDirectoryListing {
    pub entries: Vec<KernelDirectoryEntry>,
    pub continuation: Option<Vec<u8>>,
    pub visited: usize,
}
/// One READDIR reading visit as one read-only owner job.
#[derive(Clone)]
pub struct KernelDirectoryVisit {
    mount: KernelMount,
    serial: u64,
    handle: u64,
    /// When the reply shows each entry's facts (READDIRPLUS), this visit
    /// answers from memory what it holds, and the request reads only what
    /// it left.
    read: KernelDirectoryRead,
    resident: BaseView,
}
/// What the reading visit found, as plain values its request owns.
#[derive(Clone, Debug)]
pub struct KernelDirectoryWindow {
    pub page: KernelDirectoryPage,
    /// The merged names of the window, when memory answered every inherited
    /// name and kind inside the job; a reply that shows facts also takes
    /// from here every fact memory held.
    pub listing: Option<KernelDirectoryListing>,
    /// The offsets the reply may hand out. Absent when the job decided that
    /// the window lists no name.
    pub offer: Option<KernelCookieOffer>,
    /// The facts of the directory being listed, when the visit read its own
    /// local row: a reply's `dir_attributes` then costs no further read.
    pub directory: Option<ViewStat>,
    has_merged_names: bool,
}
/// The entries one reply may offer, in order, with their offsets.
#[derive(Clone, Debug)]
pub struct KernelDirectoryBatch {
    pub entries: Vec<KernelDirectoryEntry>,
    /// Where the request's next window continues when this one lists none.
    pub continuation: Option<Vec<u8>>,
    /// The offset of the first entry; each next entry's is one more.
    pub first: u64,
    /// The facts of the directory being listed, for a reply's own
    /// `post_op_attr`; absent when this window read none.
    pub directory: Option<ViewStat>,
    /// True when this window listed the directory's last name: accepting
    /// every entry of the window reaches its end, and no later reply follows.
    pub exhausted: bool,
    /// The offer whose fresh range the offsets are, to publish the accepted
    /// names with. None: the offsets are those of an already published
    /// reply with these names, and nothing is published. An offer that
    /// rewinds is published even when the reply accepts none of the names.
    pub publish: Option<KernelCookieOffer>,
    pub(crate) attribute_scope: Option<KernelDirectoryAttributeScope>,
    pub(crate) attribute_candidates: Vec<(usize, bool)>,
}
impl fmt::Debug for KernelDirectoryVisit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KernelDirectoryVisit")
            .field("mount", &self.mount)
            .field("serial", &self.serial)
            .field("handle", &self.handle)
            .field("read", &self.read)
            .finish_non_exhaustive()
    }
}
impl Workspace {
    /// `resident` answers from memory only. No I/O here. `read` names the
    /// position (continuing past names that listed nothing) and whether the
    /// reply shows each entry's facts.
    pub fn kernel_directory_visit(
        &self,
        resident: Arc<crate::CanonicalClient>,
        mount: KernelMount,
        serial: u64,
        handle: u64,
        read: KernelDirectoryRead,
    ) -> WorkspaceResult<KernelDirectoryVisit> {
        let base = self.base()?;
        if mount.engine() != self.route().engine()
            || mount.root_serial() != base.root().root_inode().serial()
        {
            return Err(OverlayError::Stale.into());
        }
        Ok(KernelDirectoryVisit {
            mount,
            serial,
            handle,
            read,
            resident: base.with_client(resident),
        })
    }
}
impl KernelDirectoryVisit {
    pub const fn mount(&self) -> KernelMount {
        self.mount
    }

    /// The visit always answers: what memory does not hold of the base is
    /// left to the one read that follows outside the owner. The reuse lookup
    /// is skipped when the job found no name, unless a cached listing
    /// is starting over and may have old positions to retire.
    /// An offset from before the handle's last rewind lists nothing.
    pub fn perform(&self, db: &Overlay) -> OverlayResult<KernelDirectoryWindow> {
        let mut page =
            db.read_kernel_directory_visit(self.mount, self.serial, self.handle, &self.read)?;
        if matches!(
            page.cursor(),
            KernelDirectoryCursor::Rewound | KernelDirectoryCursor::End
        ) {
            return Ok(KernelDirectoryWindow {
                page,
                listing: Some(KernelDirectoryListing {
                    entries: Vec::new(),
                    continuation: None,
                    visited: 0,
                }),
                offer: None,
                directory: None,
                has_merged_names: false,
            });
        }
        let merged = (self.resident.identity().0.to_bytes() == page.source().root())
            .then(|| merge(&self.resident, &page).ok())
            .flatten();
        let has_merged_names = merged.is_some();
        if self.read.attributes && page.attribute_scope().is_some() {
            if let Some(merged) = &merged {
                let missing =
                    missing_local_inodes(&page, merged.entries.iter().map(|(_, serial)| *serial));
                db.fill_kernel_directory_inodes(&mut page, &missing)?;
            }
        }
        // A reply that shows facts takes the local rows this window already
        // read and whatever else memory answers, from the base values the
        // kinds come from: no inode is read twice here, so only the names
        // memory left undecided take the one Store read.
        let facts = self.read.attributes;
        let listing = merged.and_then(|merged| listing(&self.resident, &page, merged, facts).ok());
        let restart = self.read.offset == 0 && page.directory().caches_listing();
        let offer = match &listing {
            Some(listing) if listing.entries.is_empty() && !restart => None,
            _ => Some(db.offer_kernel_cookies(&page)?),
        };
        let directory = page
            .local
            .parent_inode
            .as_ref()
            .map(|inode| ViewStat::from(inode.clone()));
        Ok(KernelDirectoryWindow {
            page,
            listing,
            offer,
            directory,
            has_merged_names,
        })
    }
}
impl KernelDirectoryWindow {
    /// The request's offset was handed out before the handle was last
    /// listed from offset 0: it is refused, and the window lists nothing.
    pub fn rewound(&self) -> bool {
        *self.page.cursor() == KernelDirectoryCursor::Rewound
    }
    /// Whether this reply needs the Store reader at all: the visit left the
    /// merge undone, or the reply shows facts of a name memory did not hold.
    /// A local directory, and a window whose inherited entries are all
    /// resident, take no reader and issue no Store read.
    pub fn needs_base(&self, attributes: bool) -> bool {
        match &self.listing {
            None => true,
            Some(listing) => attributes && listing.entries.iter().any(|entry| entry.stat.is_none()),
        }
    }
    /// The entries this window may offer and their offsets. `base` is the
    /// Workspace's base over an admitted Store reader and is required when
    /// the visit left the merge undone; it is read at the root the visit
    /// named, never at a later one.
    ///
    /// A published reply of this open directory that was listed after the
    /// same name and whose names these entries begin with is reused: the
    /// batch is exactly its names at its offsets. Otherwise the offsets are
    /// the offer's fresh range.
    ///
    /// A plain READDIR reply shows no entry's facts, so this reads no
    /// portable metadata and no file length for one: only the names, their
    /// kinds and their offsets.
    pub fn finish(self, base: Option<&BaseView>) -> WorkspaceResult<KernelDirectoryBatch> {
        self.finish_with(base, false)
    }
    /// The same for a reply that also shows what each accepted entry is, as
    /// READDIRPLUS does. Names and kinds come first — from memory in the
    /// reading visit, else here in one batch inode demand for each level of the
    /// inode tree the cache does not already answer — and the offer then
    /// truncates that window to the names this reply publishes, so only those
    /// names' facts are read: one batch length demand for them and the same
    /// per-level batches. A re-sent reply therefore reads nothing for a name it
    /// will not send. Those batches are not the whole
    /// cost of an entry:
    /// [`base_facts`] still reads an inherited inode's non-inline metadata
    /// root and a symlink's target once per entry that needs them, as the base
    /// route always did.
    pub fn finish_with(
        self,
        base: Option<&BaseView>,
        attributes: bool,
    ) -> WorkspaceResult<KernelDirectoryBatch> {
        let Self {
            page,
            listing: merged,
            offer,
            directory,
            has_merged_names,
        } = self;
        if attributes && !page.local_kinds.is_empty() {
            return Err(
                ContentError::InvalidRecord("kernel directory window without facts").into(),
            );
        }
        // The authoritative base is read at the root the visit named, and
        // only when memory did not answer the window's names or its facts.
        let undecided = attributes
            && merged
                .as_ref()
                .is_none_or(|listing| listing.entries.iter().any(|entry| entry.stat.is_none()));
        let base = match base {
            Some(base) if merged.is_none() || undecided => Some(base.at(page.source().root())?),
            _ => None,
        };
        let listing = match (merged, base.as_deref()) {
            (Some(listing), _) => listing,
            // Names and kinds only: a re-sent reply that publishes fewer
            // names than this window lists reads no fact of one it will not
            // send. `facts` reads what the truncated reply does send.
            (_, Some(base)) => {
                let listed = merge(base, &page)?;
                listing(base, &page, listed, false)?
            }
            (_, None) => {
                return Err(
                    ContentError::InvalidRecord("kernel directory window without its base").into(),
                )
            }
        };
        let mut entries = listing.entries;
        let mut truncated = false;
        let (first, publish) = match offer {
            None if entries.is_empty() => (0, None),
            None => {
                return Err(
                    ContentError::InvalidRecord("kernel directory names without offsets").into(),
                )
            }
            Some(offer) => match offer.existing() {
                Some((first, names))
                    if names.len() <= entries.len()
                        && names
                            .iter()
                            .zip(&entries)
                            .all(|(name, entry)| entry.name == *name) =>
                {
                    truncated = names.len() < entries.len();
                    entries.truncate(names.len());
                    (first, None)
                }
                _ => (offer.first(), Some(offer)),
            },
        };
        if attributes {
            if let Some(base) = base.as_deref() {
                facts(base, &page, &mut entries)?;
            }
        }
        // Finish all demanded inode reads first. A failed guess must never
        // cause the same page to be requested again to complete this reply.
        if let (Some(base), Some(cursor)) = (base.as_deref(), listing.continuation.as_ref()) {
            if page.after.as_ref().is_some_and(|after| !after.is_empty())
                && entries.len() >= 8
                && page
                    .local
                    .parent_inode
                    .as_ref()
                    .is_none_or(|row| row.born == 0)
            {
                base.warm_directory_inodes(page.local.parent, Some(cursor));
            }
        }
        let attribute_scope = if attributes && !has_merged_names {
            page.attribute_scope()
        } else {
            None
        };
        let attribute_candidates = if attribute_scope.is_some() {
            entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| local_row(&page, entry.serial).is_none())
                .map(|(index, entry)| (index, page.inherited_binding(&entry.name)))
                .collect()
        } else {
            Vec::new()
        };
        let exhausted = !truncated && listing.continuation.is_none();
        Ok(KernelDirectoryBatch {
            entries,
            continuation: listing.continuation,
            first,
            directory,
            exhausted,
            publish,
            attribute_scope,
            attribute_candidates,
        })
    }
}
/// Fills the facts a reply shows for the entries that still lack them: the
/// window's inherited serials in one batch inode demand for each level of the
/// inode tree the cache does not already answer, and the lengths of its
/// regular files in one batch length demand, so listing more names costs no
/// more of either while a deeper tree costs one more inode batch per level. A
/// local serial's facts are its current row. What
/// [`base_facts`] still reads once per entry is not batched here.
fn facts(
    base: &BaseView,
    page: &KernelDirectoryPage,
    entries: &mut [KernelDirectoryEntry],
) -> WorkspaceResult<()> {
    let mut seen = BTreeSet::new();
    let inherited: Vec<u64> = entries
        .iter()
        .filter(|entry| entry.stat.is_none() && local_row(page, entry.serial).is_none())
        .map(|entry| entry.serial)
        .filter(|serial| seen.insert(*serial))
        .collect();
    let found = inherited_values(base, page, entries, &inherited)?;
    for entry in entries.iter_mut().filter(|entry| entry.stat.is_none()) {
        entry.stat = Some(match local_row(page, entry.serial) {
            Some(row) => ViewStat::from(row.clone()),
            None => {
                let value = *found.get(&entry.serial).ok_or(ContentError::PathNotFound)?;
                base_facts(base, entry.serial, value)?
            }
        });
    }
    Ok(())
}
/// The base values of the window's inherited serials, in one batch inode
/// demand for each level of the inode tree the cache does not already answer.
fn inode_values(base: &BaseView, serials: &[u64]) -> WorkspaceResult<BTreeMap<u64, InodeValue>> {
    if serials.is_empty() {
        return Ok(BTreeMap::new());
    }
    let values = lookup_many(
        base.client().as_ref(),
        base.table(),
        serials,
        &mut InodeReadWork::default(),
    )?;
    Ok(serials
        .iter()
        .copied()
        .zip(values)
        .filter_map(|(serial, value)| Some((serial, value?)))
        .collect())
}
/// The base values of the window's inherited serials, in one batch inode
/// demand for each level of the inode tree the cache does not already answer,
/// after one length demand remembered the window's ordinary file lengths.
fn inherited_values(
    base: &BaseView,
    page: &KernelDirectoryPage,
    entries: &[KernelDirectoryEntry],
    serials: &[u64],
) -> WorkspaceResult<BTreeMap<u64, InodeValue>> {
    let values = inode_values(base, serials)?;
    // Every ordinary file's length, in directory listing order, from the one
    // demand this window makes.
    let roots: Vec<ObjectId> = serials
        .iter()
        .filter_map(|serial| values.get(serial))
        .filter(|value| value.kind == InodeKind::RegularFile)
        .map(|value| value.content_root)
        .collect();
    if !roots.is_empty() {
        let siblings: Vec<_> = entries
            .iter()
            .filter(|entry| page.inherited_binding(&entry.name))
            .filter_map(|entry| {
                let value = values.get(&entry.serial)?;
                (value.kind == InodeKind::RegularFile && value.namespace_ref_count == 1).then_some(
                    crate::base::streams::Sibling {
                        name: &entry.name,
                        serial: entry.serial,
                        root: value.content_root,
                    },
                )
            })
            .collect();
        base.look_at_files(page.directory().serial());
        base.client().provide_lengths_in_directory(
            (base.identity().0, page.directory().serial()),
            &roots,
            &siblings,
        )?;
    }
    Ok(values)
}
/// The facts of one inherited name: its base inode, the metadata every
/// attribute carries and its content length. The metadata root and a
/// symlink's target are read here one entry at a time: the base has no batch
/// port for them, and this route adds none.
fn base_facts(base: &BaseView, serial: u64, value: InodeValue) -> WorkspaceResult<ViewStat> {
    let stat =
        base.stat_resolved_with_lengths(Resolved { serial, value }, base.client().as_ref())?;
    Ok(ViewStat::of_base(stat))
}
/// The local row of one listed serial at this window's view, when it has one.
fn local_row(page: &KernelDirectoryPage, serial: u64) -> Option<&layerfs_overlay::Inode> {
    page.local_inodes
        .binary_search_by_key(&serial, |row| row.0)
        .ok()
        .map(|index| &page.local_inodes[index].1)
}
/// The kind of that row, which a window read without facts has alone.
fn local_kind(page: &KernelDirectoryPage, serial: u64) -> Option<layerfs_overlay::InodeKind> {
    match page.local_kinds.binary_search_by_key(&serial, |row| row.0) {
        Ok(index) => Some(page.local_kinds[index].1),
        Err(_) => local_row(page, serial).map(|row| row.kind),
    }
}
/// Whether a window's local rows are one of each serial, ascending.
fn ascending<T>(rows: &[(u64, T)]) -> bool {
    rows.len() <= 3 * PAGE_ROWS && rows.windows(2).all(|pair| pair[0].0 < pair[1].0)
}
/// The content kind of a local row's kind.
const fn kind_of(kind: layerfs_overlay::InodeKind) -> InodeKind {
    match kind {
        layerfs_overlay::InodeKind::File => InodeKind::RegularFile,
        layerfs_overlay::InodeKind::Directory => InodeKind::Directory,
        layerfs_overlay::InodeKind::Symlink => InodeKind::Symlink,
    }
}
/// One window's merged names over `base`, which must be the page's own base
/// root. This issues no SQL and acquires no kernel lookup reference. An
/// empty result with a continuation needs another window of the same request.
fn merge(base: &BaseView, page: &KernelDirectoryPage) -> WorkspaceResult<ListedNames> {
    let view = SourceView {
        base: base.clone(),
        source: page.source(),
    };
    if page.local.parent != page.directory().serial()
        || !ascending(&page.local_inodes)
        || !ascending(&page.local_kinds)
    {
        return Err(ContentError::InvalidRecord("kernel directory page identity").into());
    }
    if let Some(inode) = &page.local.parent_inode {
        if inode.nlink == 0 && inode.serial != view.root_serial() {
            // Rmdir/replacement removes only an empty directory. An open
            // descriptor retains that proved-empty view; ordinary unowned
            // namespace listing still refuses a removed serial.
            if inode.kind != layerfs_overlay::InodeKind::Directory || inode.entries != 0 {
                return Err(ContentError::InvalidRecord("removed kernel directory").into());
            }
            return Ok(ListedNames {
                entries: Vec::new(),
                continuation: None,
                visited: 0,
            });
        }
    }
    match view.list_from_window(page.local.parent, page.after.as_deref(), &page.local) {
        // An open handle on a directory with no local row that the base no
        // longer has: an install dropped the serial the kernel still holds.
        Err(WorkspaceError::Content(ContentError::PathNotFound))
            if page.local.parent_inode.is_none() =>
        {
            Err(OverlayError::Stale.into())
        }
        listed => listed,
    }
}
/// The listed serials without a local row in this window, each once.
fn missing_local_inodes(
    page: &KernelDirectoryPage,
    serials: impl Iterator<Item = u64>,
) -> Vec<u64> {
    let mut missing: Vec<_> = serials
        .filter(|serial| local_row(page, *serial).is_none())
        .collect();
    missing.sort_unstable();
    missing.dedup();
    missing
}
/// One window's merged names over `base` with their kinds: a local row answers
/// its own kind, and the window's inherited serials come in one batch inode
/// demand for each level of the inode tree the cache does not already answer,
/// answered in listing order. Kinds alone cost no length demand, which belongs
/// to a reply's facts. With `facts` each entry also shows what memory answers
/// about it: its local row, or its base value with the metadata and length
/// this daemon's caches hold. Anything else is absent
/// here, and the request's one Store read supplies it.
fn listing(
    base: &BaseView,
    page: &KernelDirectoryPage,
    merged: ListedNames,
    facts: bool,
) -> WorkspaceResult<KernelDirectoryListing> {
    let mut entries = Vec::with_capacity(merged.entries.len());
    // The inherited serials, and the entry of each.
    let mut inherited = Vec::with_capacity(merged.entries.len());
    let mut positions = Vec::with_capacity(merged.entries.len());
    for (name, serial) in merged.entries {
        let kind = local_kind(page, serial);
        if kind.is_none() {
            inherited.push(serial);
            positions.push(entries.len());
        }
        let row = local_row(page, serial).filter(|_| facts);
        entries.push(KernelDirectoryEntry {
            name,
            serial,
            // An inherited entry's is its base value's, below.
            kind: kind.map_or(InodeKind::RegularFile, kind_of),
            stat: row.map(|row| ViewStat::from(row.clone())),
        });
    }
    let mut found = 0;
    base.visit_values(&inherited, |index, value| {
        let entry: &mut KernelDirectoryEntry = &mut entries[positions[index]];
        entry.kind = value.kind;
        // Inline directory metadata and its zero logical length are
        // already in hand. Never pull metadata roots or lengths for a walk.
        let child = page.inline_directories()
            && value.kind == InodeKind::Directory
            && matches!(value.metadata_root, InodeMetadata::Inline(_));
        if facts || child {
            entry.stat = base_facts(base, entry.serial, *value).ok();
        }
        found += 1;
    })?;
    if found != inherited.len() {
        return Err(ContentError::PathNotFound.into());
    }
    Ok(KernelDirectoryListing {
        entries,
        continuation: merged.continuation,
        visited: merged.visited,
    })
}
