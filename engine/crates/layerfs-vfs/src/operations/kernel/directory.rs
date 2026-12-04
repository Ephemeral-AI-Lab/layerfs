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
//! do not cover is per entry and unchanged here: a non-inline metadata root,
//! a listed subdirectory's child-directory count, and a symlink's target are
//! still read once for each entry that needs them. The request then fills its
//! reply and a publishing visit records exactly the accepted names. Nothing
//! is held between the two visits or after the reply.
use crate::{BaseView, SourceView, ViewStat, Workspace, WorkspaceError, WorkspaceResult};
use layerfs_content::filesystem::tree::inode::{lookup_many, InodeReadWork};
use layerfs_content::filesystem::Resolved;
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{ContentError, ObjectId};
use layerfs_overlay::{
    KernelCookieOffer, KernelDirectoryCursor, KernelDirectoryPage, KernelMount, Overlay,
    OverlayError, OverlayResult, PAGE_ROWS,
};
use std::{collections::BTreeMap, collections::BTreeSet, fmt, sync::Arc};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KernelDirectoryEntry {
    pub name: Vec<u8>,
    pub serial: u64,
    pub kind: InodeKind,
    /// What a reply that shows this entry's facts says about it: a local
    /// entry's current row, an inherited one's immutable base inode. None
    /// until a reply that carries facts reads them outside the owner.
    pub stat: Option<ViewStat>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KernelDirectoryListing {
    pub entries: Vec<KernelDirectoryEntry>,
    pub continuation: Option<Vec<u8>>,
    pub visited: usize,
}
/// Where one enumeration request reads and what its reply shows.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct KernelDirectoryRead {
    /// The kernel offset this request resumes at.
    pub offset: u64,
    /// The name it continues after, when it continues an earlier window.
    pub after: Option<Vec<u8>>,
    /// The reply shows each entry's facts (READDIRPLUS).
    pub attributes: bool,
}
/// One READDIR reading visit as one read-only owner job.
#[derive(Clone)]
pub struct KernelDirectoryVisit {
    mount: KernelMount,
    serial: u64,
    handle: u64,
    offset: u64,
    after: Option<Vec<u8>>,
    resident: BaseView,
    /// The reply shows each entry's facts (READDIRPLUS): this visit answers
    /// from memory what it holds, and the request reads only what it left.
    attributes: bool,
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
}
impl fmt::Debug for KernelDirectoryVisit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KernelDirectoryVisit")
            .field("mount", &self.mount)
            .field("serial", &self.serial)
            .field("handle", &self.handle)
            .field("offset", &self.offset)
            .field("after", &self.after)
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
        let KernelDirectoryRead {
            offset,
            after,
            attributes,
        } = read;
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
            offset,
            after,
            resident: base.with_client(resident),
            attributes,
        })
    }
}
impl KernelDirectoryVisit {
    pub const fn mount(&self) -> KernelMount {
        self.mount
    }

    /// The visit always answers: what memory does not hold of the base is
    /// left to the one read that follows outside the owner. The reuse lookup
    /// is skipped only when the job itself found that no name is listed.
    /// An offset from before the handle's last rewind lists nothing.
    pub fn perform(&self, db: &Overlay) -> OverlayResult<KernelDirectoryWindow> {
        let mut page = db.read_kernel_directory_visit(
            self.mount,
            self.serial,
            self.handle,
            self.offset,
            self.after.as_deref(),
        )?;
        if *page.cursor() == KernelDirectoryCursor::Rewound {
            return Ok(KernelDirectoryWindow {
                page,
                listing: Some(KernelDirectoryListing {
                    entries: Vec::new(),
                    continuation: None,
                    visited: 0,
                }),
                offer: None,
                directory: None,
            });
        }
        let offered = db.offer_kernel_cookies(&page)?;
        // A warm READDIRPLUS reply only populates a bounded slice sized for
        // one kernel buffer (or an existing published reply being reused),
        // avoiding O(K^2) inode_values + memory_stat work across continuations
        // of large directories while cold misses still batch a full PAGE_ROWS.
        const READDIRPLUS_WARM_WINDOW: usize = 32;
        let warm_limit = if self.attributes {
            let existing = offered.existing().map_or(0, |(_, names)| names.len());
            existing.max(READDIRPLUS_WARM_WINDOW).min(PAGE_ROWS)
        } else {
            PAGE_ROWS
        };
        let listing = match (self.resident.identity().0.to_bytes() == page.source().root())
            .then(|| listing_limited(&self.resident, &page, warm_limit).ok())
            .flatten()
        {
            Some(Kinds {
                mut listing,
                values,
            }) => {
                // A reply that shows facts takes the local rows this window
                // already read, checks `fs_inode` for any inherited entry
                // modified in-place when the overlay has writes, and answers
                // unmodified base entries from memory.
                if self.attributes {
                    for entry in &mut listing.entries {
                        if page.has_local_inodes && local_row(&page, entry.serial).is_none() {
                            if let Some(row) = db.kernel_directory_inode(entry.serial)? {
                                entry.stat = Some(ViewStat::from(row));
                                continue;
                            }
                        }
                        entry.stat = memory_stat(
                            &self.resident,
                            &page,
                            entry.serial,
                            values.get(&entry.serial),
                        );
                    }
                    // Every entry in this window has been checked against
                    // `fs_inode`; any entry still missing `stat` is provably
                    // unmodified-base and only missed base length/metadata.
                    page.has_local_inodes = false;
                }
                Some(listing)
            }
            None => None,
        };
        let offer = match &listing {
            Some(listing) if listing.entries.is_empty() => None,
            _ => Some(offered),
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
    /// root, a listed subdirectory's child-directory count and a symlink's
    /// target once per entry that needs them, as the base route always did.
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
        } = self;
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
            (_, Some(base)) => listing(base, &page)?.listing,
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
                            .all(|(name, entry)| *name == entry.name) =>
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
        let exhausted = !truncated && listing.continuation.is_none();
        Ok(KernelDirectoryBatch {
            entries,
            continuation: listing.continuation,
            first,
            directory,
            exhausted,
            publish,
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
    let mut ordered_serials = Vec::new();
    for entry in entries.iter() {
        if entry.stat.is_none() && local_row(page, entry.serial).is_none() && seen.insert(entry.serial) {
            ordered_serials.push(entry.serial);
        }
    }
    let inherited: Vec<u64> = seen.into_iter().collect();
    let found = inherited_values(base, &inherited, &ordered_serials)?;
    for entry in entries.iter_mut().filter(|entry| entry.stat.is_none()) {
        entry.stat = match local_row(page, entry.serial) {
            Some(row) => Some(ViewStat::from(row.clone())),
            None if page.has_local_inodes => {
                // Cold directory listing while the overlay has local writes:
                // an inherited entry may have an in-place `fs_inode` update
                // absent from `fs_entry`, so omit its stat here rather than
                // publishing potentially stale base attributes.
                None
            }
            None => {
                let value = *found.get(&entry.serial).ok_or(ContentError::PathNotFound)?;
                Some(base_facts(base, entry.serial, value)?)
            }
        };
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
    serials: &[u64],
    ordered_serials: &[u64],
) -> WorkspaceResult<BTreeMap<u64, InodeValue>> {
    let values = inode_values(base, serials)?;
    // Every ordinary file's length, from the one demand this window makes,
    // ordered by directory listing order so sibling whole-file prefetch follows
    // directory walk order.
    let roots: Vec<ObjectId> = ordered_serials
        .iter()
        .filter_map(|serial| values.get(serial))
        .filter(|value| value.kind == InodeKind::RegularFile)
        .map(|value| value.content_root)
        .collect();
    if !roots.is_empty() {
        base.client().provide_lengths(&roots)?;
    }
    Ok(values)
}
/// The facts of one inherited name: its base inode, the metadata every
/// attribute carries, its content length and, for a directory, the count its
/// POSIX link count is derived from. The metadata root, a directory's child
/// directory count and a symlink's target are read here one entry at a time:
/// the base has no batch port for them, and this route adds none.
fn base_facts(base: &BaseView, serial: u64, value: InodeValue) -> WorkspaceResult<ViewStat> {
    let stat =
        base.stat_resolved_with_lengths(Resolved { serial, value }, base.client().as_ref())?;
    let subdirs = match stat.value.kind {
        InodeKind::Directory => base.subdirs(stat.value)?,
        _ => 0,
    };
    Ok(ViewStat::of_base(stat, subdirs))
}
/// The local row of one listed serial at this window's view, when it has one.
fn local_row(page: &KernelDirectoryPage, serial: u64) -> Option<&layerfs_overlay::Inode> {
    page.local_inodes
        .binary_search_by_key(&serial, |row| row.0)
        .ok()
        .map(|index| &page.local_inodes[index].1)
}
/// The content kind of a local row's kind.
const fn kind_of(kind: layerfs_overlay::InodeKind) -> InodeKind {
    match kind {
        layerfs_overlay::InodeKind::File => InodeKind::RegularFile,
        layerfs_overlay::InodeKind::Directory => InodeKind::Directory,
        layerfs_overlay::InodeKind::Symlink => InodeKind::Symlink,
    }
}
/// The facts of one entry as far as memory alone answers them: a local row,
/// or an inherited inode whose value this window's listing already read, with
/// the metadata, length and child-directory count this daemon's caches hold.
/// Anything else is absent here, and the request's one Store read supplies it.
fn memory_stat(
    base: &BaseView,
    page: &KernelDirectoryPage,
    serial: u64,
    value: Option<&InodeValue>,
) -> Option<ViewStat> {
    if let Some(row) = local_row(page, serial) {
        return Some(ViewStat::from(row.clone()));
    }
    base_facts(base, serial, *value?).ok()
}
/// One window's listed names over `base`, before their kinds and facts.
struct MergedNames {
    names: Vec<(Vec<u8>, u64)>,
    continuation: Option<Vec<u8>>,
    visited: usize,
}
/// One window's merged names over `base`, which must be the page's own base
/// root. This issues no SQL and acquires no kernel lookup reference. An
/// empty result with a continuation needs another window of the same request.
fn merge(
    base: &BaseView,
    page: &KernelDirectoryPage,
    max_entries: usize,
) -> WorkspaceResult<MergedNames> {
    let view = SourceView {
        base: base.clone(),
        source: page.source(),
    };
    if page.local.parent != page.directory().serial()
        || page.local_inodes.len() > 2 * PAGE_ROWS
        || page
            .local_inodes
            .windows(2)
            .any(|pair| pair[0].0 >= pair[1].0)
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
            return Ok(MergedNames {
                names: Vec::new(),
                continuation: None,
                visited: 0,
            });
        }
    }
    let listing = match view.list_from_window_limited(
        page.local.parent,
        page.after.as_deref(),
        page.local.clone(),
        max_entries,
    ) {
            // An open handle on a directory with no local row that the base no
            // longer has: an install dropped the serial the kernel still holds.
            Err(WorkspaceError::Content(ContentError::PathNotFound))
                if page.local.parent_inode.is_none() =>
            {
                return Err(OverlayError::Stale.into());
            }
            listing => listing?,
        };
    Ok(MergedNames {
        names: listing.entries,
        continuation: listing.continuation,
        visited: listing.visited,
    })
}
/// One window's merged names over `base` with their kinds, and the base
/// values those inherited kinds came from: a reply that shows facts takes them
/// from here, so no inode this listing read is read again.
struct Kinds {
    listing: KernelDirectoryListing,
    /// Base values of the inherited names, by serial.
    values: BTreeMap<u64, InodeValue>,
}
/// One window's merged names over `base` with their kinds: a local row answers
/// its own kind, and the window's inherited serials come in one batch inode
/// demand for each level of the inode tree the cache does not already answer.
/// Kinds alone cost no length demand, which belongs to a reply's facts.
fn listing(base: &BaseView, page: &KernelDirectoryPage) -> WorkspaceResult<Kinds> {
    listing_limited(base, page, PAGE_ROWS)
}
fn listing_limited(
    base: &BaseView,
    page: &KernelDirectoryPage,
    max_entries: usize,
) -> WorkspaceResult<Kinds> {
    let merged = merge(base, page, max_entries)?;
    let inherited: Vec<u64> = merged
        .names
        .iter()
        .map(|(_, serial)| *serial)
        .filter(|serial| local_row(page, *serial).is_none())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let values = inode_values(base, &inherited)?;
    let mut entries = Vec::with_capacity(merged.names.len());
    for (name, serial) in merged.names {
        let kind = match local_row(page, serial) {
            Some(row) => kind_of(row.kind),
            None => {
                let value = *values.get(&serial).ok_or(ContentError::PathNotFound)?;
                value.kind
            }
        };
        entries.push(KernelDirectoryEntry {
            name,
            serial,
            kind,
            stat: None,
        });
    }
    Ok(Kinds {
        listing: KernelDirectoryListing {
            entries,
            continuation: merged.continuation,
            visited: merged.visited,
        },
        values,
    })
}
