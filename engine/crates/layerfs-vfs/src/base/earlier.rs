//! The earlier versions of one captured page's fresh files, read together.
//!
//! A tree built again replaces its files with new inodes, each offered the
//! file it replaced as a delta base (#88, #352 F-063). Those files are known
//! before the first one is constructed, so on a Store that pays a round trip
//! per demand they are resolved together: one wave per inode-table level, one
//! length demand, every root in bounded batches, then the mapping pages the
//! chunk alignment walks, level by level for a bounded run of files at a
//! time.
//!
//! Every root is read, that of a small file too, though only the Save uses
//! it: an earlier version lost or damaged refuses the Commit here. The Save
//! may take what it remembers of an object an earlier Commit stored, and
//! would then store the new file against a base no one can read.
//!
//! The mapping pages asked for are the branch pages a file's page hints
//! collect and the other pages that start before the new file ends. The
//! file's own walk reads most of them, not always all: over a long run of
//! zeros, or after repeated insertions, the alignment never reaches some
//! leaves of a dense earlier version, and those are read for nothing, within
//! the batch's bytes. One of them lost or damaged then refuses a Commit that
//! one file at a time would not. What the alignment reads past the new
//! file's end, looking ahead or after a shift, it reads itself, as it does a
//! page no longer in the cache. A failed batch fails the Commit with the
//! provider's original cause.
use super::batch::{root_batches, Roots};
use super::fetch::DEMAND_IDS;
use crate::{BaseView, CanonicalClient, WorkspaceError, WorkspaceResult};
use layerfs_content::file::mapping::{
    decode_node_with_context, ExtentNode, FileState, PAGE_HINT_BRANCH_READS,
};
use layerfs_content::filesystem::tree::directory::read::{lookup_directories, DirectoryReadWork};
use layerfs_content::filesystem::{DirectoryRoot, PathName, Resolved};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, FileView, ObjectId};
use std::collections::{BTreeMap, BTreeSet};

/// Mapping bytes one extent accounts for at most, its share of the pages
/// above it and of their framing included.
const EXTENT_BYTES: u64 = 48;
/// Most framing and branch bytes of one file's mapping beside its extents.
const MAPPING_BYTES: u64 = 512;

/// One fresh file and the base file it replaces.
#[derive(Clone, Copy)]
pub(crate) struct Replaced {
    /// The fresh file's serial and length.
    pub serial: u64,
    pub size: u64,
    /// The base serial of the file it replaces.
    pub earlier: u64,
}

/// What one page's fresh files are offered. It holds one captured inode
/// page's rows at most, and no object: those are in the client's cache.
#[derive(Default)]
pub(crate) struct Earlier {
    /// Each fresh serial with its earlier version's content root, by serial.
    roots: Vec<(u64, Option<ObjectId>)>,
    /// The chunked earlier versions of the files to construct in chunks, in
    /// construction order, each with the new file's serial and length.
    mappings: Vec<(u64, u64, FileState)>,
    /// How many of `mappings` were asked for already.
    asked: usize,
    /// Batches of mapping pages asked for.
    pub(crate) batches: u64,
}

/// One file's mapping pages still to be asked for, level by level.
struct Walk {
    /// Length of the new file: no leaf that starts later is asked for.
    size: u64,
    /// Branch pages named, the root included.
    branches: usize,
    pages: Vec<Page>,
}
struct Page {
    id: ObjectId,
    root: bool,
    height: u8,
    /// Logical offset the page starts at.
    start: u64,
}
impl Walk {
    fn new(size: u64, state: FileState) -> Self {
        let root = Page {
            id: state.mapping_root,
            root: true,
            height: state.tree_level,
            start: 0,
        };
        Self {
            size,
            branches: usize::from(state.tree_level > 0),
            pages: vec![root],
        }
    }
    /// Replaces the pages, all in the cache now, by those to ask for below
    /// them. A leaf's payloads are named, never read, by the alignment.
    fn descend(&mut self, client: &CanonicalClient) -> ContentResult<()> {
        for page in std::mem::take(&mut self.pages) {
            let Some(height) = page.height.checked_sub(1) else {
                continue;
            };
            let canonical = client.read_canonical_shared(page.id)?;
            let node = decode_node_with_context(&canonical, page.root)?;
            let ExtentNode::Branch { children, .. } = node else {
                continue;
            };
            let mut start = page.start;
            for child in children {
                let end = page
                    .start
                    .checked_add(child.cumulative_logical_end)
                    .ok_or(ContentError::LengthOverflow)?;
                let hinted = height > 0 && self.branches < PAGE_HINT_BRANCH_READS;
                if hinted || start < self.size {
                    self.branches += usize::from(height > 0);
                    self.pages.push(Page {
                        id: child.child_object_id,
                        root: false,
                        height,
                        start,
                    });
                }
                start = end;
            }
        }
        Ok(())
    }
}

impl Earlier {
    /// The root offered to the fresh file `serial`, its mapping in the cache
    /// with those of the files after it, as far as one batch's bytes go.
    pub(crate) fn root(&mut self, base: &BaseView, serial: u64) -> ContentResult<Option<ObjectId>> {
        let next = self.mappings.get(self.asked);
        if next.is_some_and(|(next, ..)| *next <= serial) {
            self.ask(&base.client())?;
        }
        Ok(self.offered(serial))
    }
    fn offered(&self, serial: u64) -> Option<ObjectId> {
        let at = self
            .roots
            .binary_search_by_key(&serial, |(fresh, _)| *fresh)
            .ok()?;
        self.roots[at].1
    }
    /// Fetches the mappings of the next run of files: a level of all of them
    /// per demand, within one batch's bytes together. A mapping larger than
    /// that alone is left to its own file's walk.
    fn ask(&mut self, client: &CanonicalClient) -> ContentResult<()> {
        let budget = client.batch_budget()? as u64;
        let mut bytes = 0_u64;
        let mut walks: Vec<Walk> = Vec::new();
        while let Some((_, size, state)) = self.mappings.get(self.asked) {
            let cost = state
                .extent_count
                .saturating_mul(EXTENT_BYTES)
                .saturating_add(MAPPING_BYTES);
            if !walks.is_empty() && bytes.saturating_add(cost) > budget {
                break;
            }
            self.asked += 1;
            if cost > budget {
                continue;
            }
            bytes += cost;
            walks.push(Walk::new(*size, *state));
        }
        loop {
            let ids = distinct(
                walks
                    .iter()
                    .flat_map(|walk| walk.pages.iter().map(|p| p.id)),
            );
            if ids.is_empty() {
                return Ok(());
            }
            for ids in ids.chunks(DEMAND_IDS) {
                client.fetch_ahead(ids)?;
                self.batches += 1;
            }
            for walk in &mut walks {
                walk.descend(client)?;
            }
        }
    }
}

/// `ids` without repeats, in order: hardlinked and equal files share a root.
fn distinct(ids: impl Iterator<Item = ObjectId>) -> Vec<ObjectId> {
    let mut seen = BTreeSet::new();
    ids.filter(|id| seen.insert(*id)).collect()
}

impl BaseView {
    /// [`Self::values`], each value remembered as [`Self::inode`] does.
    fn known_values(&self, serials: &[u64]) -> ContentResult<Vec<Option<InodeValue>>> {
        let values = self.values(serials)?;
        let (client, table) = (self.client(), self.table());
        for (serial, value) in serials.iter().zip(&values) {
            if let Some(value) = value {
                client.remember_inode(table.root, *serial, *value);
            }
        }
        Ok(values)
    }
    /// [`Self::child`] of each of `wanted`, every level of the inode table
    /// and of the directories one demand for all of them. A name whose
    /// parent the base does not hold, or not as a directory, and a name the
    /// base does not bind are `None`.
    pub(crate) fn children(
        &self,
        wanted: &[(u64, PathName)],
    ) -> ContentResult<Vec<Option<Resolved>>> {
        let mut parents: Vec<u64> = wanted.iter().map(|(parent, _)| *parent).collect();
        parents.dedup();
        let values = self.known_values(&parents)?;
        let directories: BTreeMap<u64, DirectoryRoot> = parents
            .into_iter()
            .zip(values)
            .filter_map(|(parent, value)| {
                let value = value.filter(|value| value.kind == InodeKind::Directory)?;
                Some((parent, DirectoryRoot(value.content_root)))
            })
            .collect();
        let mut asked = Vec::new();
        let mut names = Vec::new();
        for (index, (parent, name)) in wanted.iter().enumerate() {
            if let Some(root) = directories.get(parent) {
                asked.push(index);
                names.push((*root, name.clone()));
            }
        }
        let client = self.client();
        let work = &mut DirectoryReadWork::default();
        let found = lookup_directories(client.as_ref(), &names, work)?;
        let bound: Vec<(usize, u64)> = asked
            .into_iter()
            .zip(found)
            .filter_map(|(index, serial)| Some((index, serial?)))
            .collect();
        let serials: Vec<u64> = bound.iter().map(|(_, serial)| *serial).collect();
        let values = self.known_values(&serials)?;
        let mut children = vec![None; wanted.len()];
        for ((index, serial), value) in bound.into_iter().zip(values) {
            children[index] = value.map(|value| Resolved { serial, value });
        }
        Ok(children)
    }
    /// The earlier versions of `replaced`, a captured page's fresh files in
    /// serial order. One the base does not hold, or not as a regular file,
    /// offers nothing.
    ///
    /// The provider's lengths are asked together, remembered ones too: a root
    /// the provider no longer finds refuses the Commit here, as reading it
    /// would. The Save would else store the new file against it, by the place
    /// its list of similar files keeps, and the file could not be read.
    ///
    /// Then every root is read, in bounded batches, and its own length checked
    /// against the provider's. To a file of at least `chunked_from`,
    /// constructed in chunks, an earlier version stored whole has no chunk to
    /// offer and is dropped.
    pub(crate) fn earlier(
        &self,
        replaced: &[Replaced],
        chunked_from: u64,
        whole_file_raw_limit: usize,
    ) -> WorkspaceResult<Earlier> {
        if replaced.is_empty() {
            return Ok(Earlier::default());
        }
        let client = self.client();
        let serials: Vec<u64> = replaced.iter().map(|file| file.earlier).collect();
        let mut roots: Vec<(u64, Option<ObjectId>)> = replaced
            .iter()
            .zip(self.known_values(&serials)?)
            .map(|(file, value)| {
                let regular = value.filter(|value| value.kind == InodeKind::RegularFile);
                (file.serial, regular.map(|value| value.content_root))
            })
            .collect();
        let aligned: Vec<(usize, ObjectId)> = replaced
            .iter()
            .zip(&roots)
            .enumerate()
            .filter(|(_, (file, _))| file.size >= chunked_from)
            .filter_map(|(index, (_, (_, root)))| Some((index, (*root)?)))
            .collect();
        let offered = distinct(roots.iter().filter_map(|(_, root)| *root));
        let lengths = client.provided_lengths(&offered)?;
        let wanted: Roots = offered.into_iter().zip(lengths).collect();
        let budget = client.batch_budget()?;
        let (batches, alone) = root_batches(&wanted, budget, whole_file_raw_limit);
        let mut states = BTreeMap::new();
        for batch in batches {
            let ids: Vec<ObjectId> = batch.iter().map(|(root, _)| *root).collect();
            client.fetch_ahead(&ids)?;
            // Read out before the next batch may take their room.
            for (root, length) in batch {
                states.insert(root, state(&client, root, length)?);
            }
        }
        for (root, length) in alone {
            states.insert(root, state(&client, root, length)?);
        }
        let mut mappings = Vec::new();
        for (index, root) in aligned {
            match states.get(&root).copied().flatten() {
                Some(state) => mappings.push((replaced[index].serial, replaced[index].size, state)),
                None => roots[index].1 = None,
            }
        }
        Ok(Earlier {
            roots,
            mappings,
            asked: 0,
            batches: 0,
        })
    }
}

/// The mapping state of the file root `root`, `None` when it is stored whole;
/// its own length is the `length` the provider gave.
fn state(
    client: &CanonicalClient,
    root: ObjectId,
    length: u64,
) -> WorkspaceResult<Option<FileState>> {
    let view = FileView::from_canonical(root, client.read_canonical_shared(root)?)?;
    if view.logical_len() != length {
        return Err(WorkspaceError::Content(ContentError::LengthMismatch {
            expected: length,
            actual: view.logical_len(),
        }));
    }
    Ok(view.file_state()?)
}
