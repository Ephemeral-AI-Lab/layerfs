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
    KernelCookieOffer, KernelDirectoryAttributeScope, KernelDirectoryCursor, KernelDirectoryPage,
    KernelMount, Overlay, OverlayError, OverlayResult, PAGE_ROWS,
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
/// Byte bound of one kernel directory reply, after subtracting fixed headers
/// and dot entries already written. Used to size name selection and truncate
/// to the fitting prefix before fetching attributes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KernelDirectoryBudget {
    /// Remaining reply bytes available for listed directory entries.
    pub bytes: usize,
    /// Fixed wire bytes per entry before the name bytes.
    pub entry_overhead: usize,
    /// Wire alignment multiple per entry (8 for FUSE, 4 for NFS XDR).
    pub align: usize,
}
impl KernelDirectoryBudget {
    /// Wire size of one entry with `name_len` name bytes.
    pub const fn entry_size(&self, name_len: usize) -> usize {
        let align = if self.align == 0 { 1 } else { self.align };
        (self.entry_overhead + name_len).next_multiple_of(align)
    }
    /// Upper bound on how many entries can fit in `self.bytes` (at least 1, at
    /// most [`PAGE_ROWS`]).
    pub const fn max_entries(&self) -> usize {
        let min_entry = self.entry_size(1);
        if min_entry == 0 {
            return PAGE_ROWS;
        }
        let cap = self.bytes / min_entry;
        if cap == 0 {
            1
        } else if cap > PAGE_ROWS {
            PAGE_ROWS
        } else {
            cap
        }
    }
    /// Number of entries in `names` that fit within `self.bytes`.
    pub fn fitting_names(&self, names: &[(Vec<u8>, u64)]) -> usize {
        let mut used = 0_usize;
        let mut count = 0_usize;
        for (name, _) in names {
            let size = self.entry_size(name.len());
            if used.saturating_add(size) > self.bytes {
                break;
            }
            used += size;
            count += 1;
        }
        count
    }
    /// Number of entries in `entries` that fit within `self.bytes`.
    pub fn fitting_entries(&self, entries: &[KernelDirectoryEntry]) -> usize {
        let mut used = 0_usize;
        let mut count = 0_usize;
        for entry in entries {
            let size = self.entry_size(entry.name.len());
            if used.saturating_add(size) > self.bytes {
                break;
            }
            used += size;
            count += 1;
        }
        count
    }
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
    /// Optional reply byte budget bounding name selection and fact fetching.
    pub budget: Option<KernelDirectoryBudget>,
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
    budget: Option<KernelDirectoryBudget>,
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
    budget: Option<KernelDirectoryBudget>,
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
            budget,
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
            budget,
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
            self.attributes,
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
                has_merged_names: false,
                budget: self.budget,
            });
        }
        let existing_len = if self.budget.is_some() {
            db.published_kernel_cookie_len(&page)?
        } else {
            0
        };
        let merge_limit = self.budget.map_or(PAGE_ROWS, |b| {
            b.max_entries().max(existing_len).min(PAGE_ROWS)
        });
        let mut merged = (self.resident.identity().0.to_bytes() == page.source().root())
            .then(|| merge_limited(&self.resident, &page, merge_limit).ok())
            .flatten();
        if let (Some(budget), Some(merged)) = (self.budget, merged.as_mut()) {
            if existing_len == 0 && !merged.names.is_empty() {
                let keep = budget.fitting_names(&merged.names).max(1);
                if keep < merged.names.len() {
                    merged.names.truncate(keep);
                    merged.continuation = Some(merged.names[keep - 1].0.clone());
                }
            }
        }
        let has_merged_names = merged.is_some();
        if self.attributes && page.attribute_scope().is_some() {
            if let Some(merged) = &merged {
                let missing =
                    missing_local_inodes(&page, merged.names.iter().map(|(_, serial)| *serial));
                db.fill_kernel_directory_inodes(&mut page, &missing)?;
            }
        }
        let listing = merged
            .and_then(|merged| listing(&self.resident, &page, merged).ok())
            .map(|Kinds { listing, values }| {
                let mut listing = listing;
                // A reply that shows facts takes the local rows this window
                // already read and whatever else memory answers, from the base
                // values the kinds came from: no inode is read twice here, so
                // only the names memory left undecided take the one Store read.
                if self.attributes {
                    for entry in &mut listing.entries {
                        entry.stat = memory_stat(
                            &self.resident,
                            &page,
                            entry.serial,
                            values.get(&entry.serial),
                        );
                    }
                }
                listing
            });
        let offer = match &listing {
            Some(listing) if listing.entries.is_empty() => None,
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
            budget: self.budget,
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
    /// READDIRPLUS does. Names and kinds come first — trimmed to the reply
    /// buffer's wire budget when provided — and the offer then truncates that
    /// window to the names this reply publishes, so only those names' facts are
    /// read in batched waves (inode values, regular-file lengths, non-inline
    /// portable metadata roots, symlink targets, and bounded child-directory
    /// counts). A re-sent reply therefore reads nothing for a name it will not
    /// send.
    pub fn finish_with(
        self,
        base: Option<&BaseView>,
        attributes: bool,
    ) -> WorkspaceResult<KernelDirectoryBatch> {
        let budget = self.budget;
        self.finish_with_budget(base, attributes, budget)
    }
    /// Same as [`Self::finish_with`], applying an explicit reply byte `budget`
    /// to bound name selection and truncate entries before fetching facts.
    pub fn finish_with_budget(
        self,
        base: Option<&BaseView>,
        attributes: bool,
        budget: Option<KernelDirectoryBudget>,
    ) -> WorkspaceResult<KernelDirectoryBatch> {
        let Self {
            page,
            listing: merged,
            offer,
            directory,
            has_merged_names,
            budget: initial_budget,
        } = self;
        let effective_budget = budget.or(initial_budget);
        let existing_len = offer
            .as_ref()
            .and_then(|o| o.existing())
            .map_or(0, |(_, names)| names.len());
        let merge_limit = effective_budget.map_or(PAGE_ROWS, |b| {
            b.max_entries().max(existing_len).min(PAGE_ROWS)
        });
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
                let mut merged = merge_limited(base, &page, merge_limit)?;
                if let Some(budget) = effective_budget {
                    if existing_len == 0 && !merged.names.is_empty() {
                        let keep = budget.fitting_names(&merged.names).max(1);
                        if keep < merged.names.len() {
                            merged.names.truncate(keep);
                            merged.continuation = Some(merged.names[keep - 1].0.clone());
                        }
                    }
                }
                listing(base, &page, merged)?.listing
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
                            .all(|(name, entry)| *name == entry.name) =>
                {
                    truncated = names.len() < entries.len();
                    entries.truncate(names.len());
                    (first, None)
                }
                _ => (offer.first(), Some(offer)),
            },
        };
        if let Some(budget) = effective_budget {
            if !entries.is_empty() {
                let keep = budget.fitting_entries(&entries).max(1);
                if keep < entries.len() {
                    truncated = true;
                    entries.truncate(keep);
                }
            }
        }
        if attributes {
            if let Some(base) = base.as_deref() {
                facts(base, &page, &mut entries)?;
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
/// inode tree the cache does not already answer, regular-file lengths in one
/// batch length demand, non-inline portable metadata roots and symlink targets
/// in batched canonical reads, and child-directory link counts within an
/// independent bounded serial budget. A cold subdirectory whose link count
/// exceeds that budget is left with `stat = None` so the caller emits its name
/// and real inode without attributes and a later LOOKUP derives the exact count.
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
    let mut portable_items = Vec::new();
    let mut symlink_roots = Vec::new();
    let mut dir_values = Vec::new();
    for value in found.values() {
        if value.metadata_root.root().is_some() {
            portable_items.push((value.metadata_root, value.kind));
        }
        match value.kind {
            InodeKind::Symlink => symlink_roots.push(value.content_root),
            InodeKind::Directory => dir_values.push(*value),
            InodeKind::RegularFile => {}
        }
    }
    if !portable_items.is_empty() {
        base.client().provide_portable(&portable_items)?;
    }
    if !symlink_roots.is_empty() {
        base.client().provide_canonical(&symlink_roots)?;
    }
    if !dir_values.is_empty() {
        base.provide_subdirs_bounded(
            &dir_values,
            crate::base::link_counts::READDIRPLUS_SUBDIR_SERIAL_BUDGET,
        )?;
    }
    for entry in entries.iter_mut().filter(|entry| entry.stat.is_none()) {
        entry.stat = match local_row(page, entry.serial) {
            Some(row) => Some(ViewStat::from(row.clone())),
            None => {
                let value = *found.get(&entry.serial).ok_or(ContentError::PathNotFound)?;
                base_facts_bounded(base, entry.serial, value)?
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
        base.client().provide_lengths_in_directory(
            (base.identity().0, page.directory().serial()),
            &roots,
            &siblings,
        )?;
    }
    Ok(values)
}
/// The facts of one inherited name for a batched READDIRPLUS window.
/// Returns `Ok(None)` when a listed subdirectory's child-directory count was
/// not remembered within the window's bounded subdir-count budget so the caller
/// can emit its name and real inode without attributes.
fn base_facts_bounded(
    base: &BaseView,
    serial: u64,
    value: InodeValue,
) -> WorkspaceResult<Option<ViewStat>> {
    let subdirs = match value.kind {
        InodeKind::Directory => match base.remembered_subdirs(value)? {
            Some(count) => count,
            None => return Ok(None),
        },
        _ => 0,
    };
    let stat =
        base.stat_resolved_with_lengths(Resolved { serial, value }, base.client().as_ref())?;
    Ok(Some(ViewStat::of_base(stat, subdirs)))
}
/// The facts of one inherited name from resident memory alone.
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
fn merge_limited(
    base: &BaseView,
    page: &KernelDirectoryPage,
    max_entries: usize,
) -> WorkspaceResult<MergedNames> {
    let view = SourceView {
        base: base.clone(),
        source: page.source(),
    };
    if page.local.parent != page.directory().serial()
        || page.local_inodes.len() > 3 * PAGE_ROWS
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
fn listing(
    base: &BaseView,
    page: &KernelDirectoryPage,
    merged: MergedNames,
) -> WorkspaceResult<Kinds> {
    let inherited = missing_local_inodes(page, merged.names.iter().map(|(_, serial)| *serial));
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
