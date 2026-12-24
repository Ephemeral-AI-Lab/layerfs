//! The pinned snapshot and its depth-first walk. The walk lists each
//! directory page once, emits its folders' records, and hands its files and
//! links to the export's readers ([`super::pipeline`]) as jobs; each
//! folder's own metadata goes after everything below it.
use crate::data::project::init::tree::Record;
use layerfs_content::compare::{memo::Memo, tree::TreeTable};
use layerfs_content::file::FileView;
use layerfs_content::filesystem::{
    name::path::PathName,
    tree::{
        directory::read::{list_after, lookup_many, DirectoryReadWork},
        pages::DirectoryRoot,
    },
    FilesystemRootId,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{AuthenticatedObjects, ObjectId};
use layerfs_history::NodeId;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_protocol::sdk::{hex, node_text, short};
use layerfs_storage::ReadCache;
use layerfs_store_service::filesystem::cache::Cached;
use layerfs_store_service::filesystem::tree::visibility::Visibility;
use layerfs_store_service::store::{Store, StorePorts};
use layerfs_store_service::StoreService;
use layerfs_store_service::{
    history::{resolve, saved, MAIN},
    lookup,
};
use std::sync::Arc;

use super::read::{folder_meta, Job, Leaf};
use super::records::Parts;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Directory entries read per B-tree page wave.
const DIRECTORY_WINDOW: usize = 64;
const DIRECTORY_BYTES: usize = 8192;

pub(super) struct PinnedSnapshot {
    /// The Store its readers open a session on each, at the pin's scope.
    pub(super) store: Arc<Store>,
    pub(super) scope: ObjectId,
    /// A regular file shorter than this keeps its bytes in its root.
    pub(super) whole_file_below: u64,
    /// The caller's clock for a comparison: a file that equals the prior
    /// snapshot's keeps that one's mtime, any other takes this.
    pub(super) build: Option<(i64, u32)>,
    pub(super) reader: Arc<StorePorts>,
    pub(super) label: String,
    pub(super) node: String,
    pub(super) root: String,
    /// Where the export's `total` starts: the bytes the node's record counts
    /// (regular files once per inode, hidden ones included) for the whole
    /// tree, a file's length for one file, a symlink's 0, and none for a
    /// folder below the root (no record counts it; `total` follows `done`).
    pub(super) total: Option<u64>,
    tree: TreeTable,
    /// §4.3: the pinned node's marker visibility. Hidden entries are omitted
    /// from the exported folder and from its counts.
    visibility: Visibility,
    comparison: Option<Comparison>,
    /// The exported entry: the root, or the one `path` names.
    pub(super) start: Start,
}

/// The entry an export starts from.
pub(super) struct Start {
    /// Its path relative to the root, without the leading `/`: empty for
    /// the root. Hidden-path checks below it join this prefix.
    pub(super) prefix: Vec<u8>,
    pub(super) value: InodeValue,
    /// The comparison tree's entry at the same path, when there is one.
    pub(super) prior: Option<InodeValue>,
}

impl PinnedSnapshot {
    /// The exported entry's name when it is a file or symlink: the export
    /// writes that one entry, named so in staging, and places it as the
    /// destination. `None` for a folder, which becomes the destination.
    pub(super) fn entry(&self) -> Option<&[u8]> {
        (self.start.value.kind != InodeKind::Directory).then(|| {
            self.start
                .prefix
                .rsplit(|b| *b == b'/')
                .next()
                .unwrap_or(&[])
        })
    }
}

struct Comparison {
    tree: TreeTable,
    visibility: Visibility,
    time: (i64, u32),
}

/// Resolves `(project, branch, at)` once into an immutable `(NodeId,
/// ObjectId, TreeTable)` snapshot: the Branch's head, or the Commit `at`
/// names (a full id or a prefix of 8 or more characters, resolved in one
/// read), which must be in the Branch's history. `path`, a checked absolute
/// path other than `/`, picks the one folder, file or symlink exported; a
/// missing or hidden one is refused before anything is written.
pub(super) fn pin_snapshot(
    service: &StoreService,
    project: &str,
    branch: &str,
    at: Option<&str>,
    path: Option<&str>,
    build: Option<(&str, (i64, u32))>,
) -> Result<PinnedSnapshot> {
    let stack = lookup::project(&service.store, project)?;
    let node = match (at, branch == MAIN) {
        (Some(at), _) => {
            let full = resolve::commit(&service.store, &stack, at)?.text();
            saved::resolve_context(&service.store, &stack, branch, Some(&full))?
        }
        (None, true) => NodeId::Layer(stack.head_layer),
        (None, false) => {
            let branch_rec = lookup::branch(&service.store, &stack, branch)?;
            lookup::branch_node(&branch_rec)
        }
    };
    let label = format!("{branch}@{}", short(node));
    // the node's one record names its root and its recorded logical bytes
    // (regular files once per inode), the export's `total` (H1)
    let (root, logical) = match lookup::node_record(&service.store, node)? {
        lookup::NodeRecord::Commit(record) => (record.root, record.meta.statistics.logical),
        lookup::NodeRecord::Layer(record) => (record.root, record.logical),
    };
    let reader = service.store.ports(stack.scope);
    let tree = TreeTable::open(reader.as_ref(), FilesystemRootId(root)).map_err(lookup::content)?;
    // The pinned node's stack and serial, fail-closed: a marker read error
    // must refuse the export rather than export a removed path.
    let visibility = Visibility::for_node(&service.store, node)?;
    let comparison = if let Some((against, time)) = build {
        let base = resolve::commit(&service.store, &stack, against)?;
        if base.node() == node {
            None
        } else {
            Some(Comparison {
                tree: TreeTable::open(reader.as_ref(), FilesystemRootId(base.root()))
                    .map_err(lookup::content)?,
                visibility: Visibility::for_node(&service.store, base.node())?,
                time,
            })
        }
    } else {
        None
    };
    let objects: &dyn AuthenticatedObjects = reader.as_ref();
    let prefix = path
        .map(|path| path.trim_start_matches('/').as_bytes().to_vec())
        .unwrap_or_default();
    let value = if prefix.is_empty() {
        root_entry(objects, &tree, "snapshot")?
    } else {
        let shown = path.unwrap_or("/");
        if let Some(frontier) = visibility.hidden_relative(&prefix) {
            return Err(Visibility::refusal(shown, frontier));
        }
        entry_at(objects, &tree, &prefix)?
            .ok_or_else(|| refused("NotFound", format!("{shown} does not exist at {label}")))?
    };
    let prior = match &comparison {
        Some(comparison) if comparison.visibility.hidden_relative(&prefix).is_none() => {
            if prefix.is_empty() {
                Some(root_entry(objects, &comparison.tree, "comparison")?)
            } else {
                entry_at(objects, &comparison.tree, &prefix)?
            }
        }
        _ => None,
    };
    let total = match value.kind {
        _ if prefix.is_empty() => Some(logical),
        InodeKind::Directory => None,
        InodeKind::Symlink => Some(0),
        InodeKind::RegularFile => {
            let canonical = objects
                .read_canonical(value.content_root)
                .map_err(lookup::content)?;
            let view =
                FileView::from_canonical(value.content_root, canonical).map_err(lookup::content)?;
            Some(view.logical_len())
        }
    };
    Ok(PinnedSnapshot {
        store: service.store.clone(),
        scope: stack.scope,
        whole_file_below: service.store.policy().small_file_threshold_bytes(),
        build: comparison.as_ref().map(|comparison| comparison.time),
        reader,
        label,
        node: node_text(node),
        root: hex(root.as_bytes()),
        total,
        tree,
        visibility,
        comparison,
        start: Start {
            prefix,
            value,
            prior,
        },
    })
}

/// A tree's root entry, which must be a folder.
fn root_entry(
    reader: &dyn AuthenticatedObjects,
    tree: &TreeTable,
    what: &str,
) -> Result<InodeValue> {
    let value = tree
        .value(reader, tree.root_serial())
        .map_err(lookup::content)?
        .ok_or_else(|| lookup::failed(format!("missing {what} root inode")))?;
    if value.kind != InodeKind::Directory {
        return Err(lookup::failed(format!("{what} root is not a directory")));
    }
    Ok(value)
}

/// The entry at `relative` (a checked path without the leading `/`), one
/// lookup per component; `None` when a component is missing or a parent is
/// not a folder.
fn entry_at(
    reader: &dyn AuthenticatedObjects,
    tree: &TreeTable,
    relative: &[u8],
) -> Result<Option<InodeValue>> {
    let mut value = root_entry(reader, tree, "snapshot")?;
    for component in relative.split(|b| *b == b'/') {
        if value.kind != InodeKind::Directory {
            return Ok(None);
        }
        let text = std::str::from_utf8(component)
            .map_err(|_| refused("InvalidInput", "`path` must be valid UTF-8"))?;
        let name = PathName::new(text).map_err(lookup::content)?;
        let serial = lookup_many(
            reader,
            DirectoryRoot(value.content_root),
            &[name],
            &mut DirectoryReadWork::default(),
        )
        .map_err(lookup::content)?
        .into_iter()
        .next()
        .flatten();
        let Some(serial) = serial else {
            return Ok(None);
        };
        let Some(next) = tree.value(reader, serial).map_err(lookup::content)? else {
            return Err(lookup::failed("missing bound inode"));
        };
        value = next;
    }
    Ok(Some(value))
}

#[derive(Default)]
pub(super) struct Counts {
    pub(super) files: u64,
    pub(super) directories: u64,
    pub(super) symlinks: u64,
    pub(super) bytes: u64,
}

/// What the walk hands its work to, in the order it meets it.
pub(super) trait Intake {
    /// A part holding the records that create folders.
    fn folders(&mut self, part: Vec<u8>) -> Result<()>;
    /// The files and links directly in folder `id`: how many jobs they became.
    /// `reader` is the walk's own, for a job it reads itself.
    fn leaves(&mut self, id: u64, leaves: Vec<Leaf>, reader: &Cached<'_>) -> Result<usize>;
    /// A folder is closed: its own metadata goes after everything below it.
    fn closed(&mut self, folder: Closed) -> Result<()>;
    /// The walk ended: what it queued is read, then the readers end.
    fn rest(&mut self, reader: &Cached<'_>) -> Result<()>;
}

/// A folder the walk listed every entry of, and walked every folder below.
pub(super) struct Closed {
    pub(super) id: u64,
    pub(super) parent: Option<u64>,
    /// The jobs offered for the files and links directly in it.
    pub(super) jobs: usize,
    /// Its own metadata record.
    pub(super) meta: Vec<u8>,
}

/// A folder being walked.
struct DirFrame {
    id: u64,
    parent: Option<u64>,
    rel: Vec<u8>,
    value: InodeValue,
    prior: Option<InodeValue>,
    after: Option<PathName>,
    exhausted: bool,
    /// The jobs offered for the files and links directly in it.
    jobs: usize,
}

impl Comparison {
    fn children(
        &self,
        reader: &dyn AuthenticatedObjects,
        prior: InodeValue,
        current: InodeValue,
        bindings: &[(PathName, u64)],
    ) -> Result<Vec<Option<InodeValue>>> {
        let serials = if prior.content_root == current.content_root {
            bindings.iter().map(|(_, serial)| Some(*serial)).collect()
        } else {
            let names: Vec<_> = bindings.iter().map(|(name, _)| name.clone()).collect();
            lookup_many(
                reader,
                DirectoryRoot(prior.content_root),
                &names,
                &mut DirectoryReadWork::default(),
            )
            .map_err(lookup::content)?
        };
        let found: Vec<_> = serials.iter().flatten().copied().collect();
        let mut values = self
            .tree
            .values(reader, &found)
            .map_err(lookup::content)?
            .into_iter();
        serials
            .into_iter()
            .map(|serial| match serial {
                None => Ok(None),
                Some(_) => values
                    .next()
                    .flatten()
                    .map(Some)
                    .ok_or_else(|| lookup::failed("missing comparison inode")),
            })
            .collect()
    }
}

/// Walks the pinned snapshot depth-first through `Cached` + `Memo`. A
/// directory page's folders are created and its files and links offered as
/// jobs before the walk descends into them; a folder's own metadata is
/// handed over last, as the strict writer needs it.
pub(super) fn walk(pinned: &PinnedSnapshot, intake: &mut dyn Intake) -> Result<Counts> {
    let cached = Cached::new(&pinned.reader)?;
    let memo = Memo::new(&cached);
    let start = &pinned.start;
    let mut counts = Counts::default();
    // hidden-path checks see each entry's path from the root
    let from_root = |rel: &[u8]| -> Vec<u8> {
        if start.prefix.is_empty() {
            return rel.to_vec();
        }
        let mut full = start.prefix.clone();
        full.push(b'/');
        full.extend_from_slice(rel);
        full
    };
    let mut next_folder = 1u64;
    let mut stack = vec![DirFrame {
        id: 0,
        parent: None,
        rel: Vec::new(),
        value: start.value,
        prior: start
            .prior
            .filter(|entry| entry.kind == InodeKind::Directory),
        after: None,
        exhausted: false,
        jobs: 0,
    }];

    while let Some(frame) = stack.last_mut() {
        if frame.exhausted {
            let finished = stack.pop().expect("active directory frame");
            // the folder's own metadata follows everything below it
            let meta = folder_meta(&finished.rel, &finished.value, &memo)?;
            intake.closed(Closed {
                id: finished.id,
                parent: finished.parent,
                jobs: finished.jobs,
                meta,
            })?;
            continue;
        }
        let page = list_after(
            &memo,
            DirectoryRoot(frame.value.content_root),
            frame.after.as_ref(),
            DIRECTORY_WINDOW,
            DIRECTORY_BYTES,
            &mut DirectoryReadWork::default(),
        )
        .map_err(lookup::content)?;
        frame.exhausted = page.continuation.is_none();
        frame.after = page.continuation;
        let serials: Vec<u64> = page.entries.iter().map(|(_, s)| *s).collect();
        let values = pinned
            .tree
            .values(&memo, &serials)
            .map_err(lookup::content)?;
        let prior = match (&pinned.comparison, frame.prior) {
            (Some(comparison), Some(directory)) => {
                comparison.children(&memo, directory, frame.value, &page.entries)?
            }
            _ => Vec::new(),
        };
        let prior = prior.into_iter().chain(std::iter::repeat(None));
        let mut leaves = Vec::new();
        let mut children = Vec::new();
        {
            let mut sink = |part: Vec<u8>, _: &[u64]| intake.folders(part);
            let mut folders = Parts::new(&mut sink);
            for (((name, _), value), prior) in page.entries.into_iter().zip(values).zip(prior) {
                let value = value.ok_or_else(|| lookup::failed("missing bound inode"))?;
                let mut rel = frame.rel.clone();
                if !rel.is_empty() {
                    rel.push(b'/');
                }
                rel.extend_from_slice(name.as_bytes());
                // A hidden entry is omitted; a hidden directory's subtree with it, as
                // the read surface omits it and the marker hides everything below it.
                let full = from_root(&rel);
                if pinned.visibility.hidden_relative(&full).is_some() {
                    continue;
                }
                let prior = prior.filter(|_| {
                    pinned.comparison.as_ref().is_some_and(|comparison| {
                        comparison.visibility.hidden_relative(&full).is_none()
                    })
                });
                if value.kind == InodeKind::Directory {
                    counts.directories += 1;
                    folders.push(Record::Directory { path: &rel })?;
                    children.push(DirFrame {
                        id: next_folder,
                        parent: Some(frame.id),
                        rel,
                        value,
                        prior: prior.filter(|entry| entry.kind == InodeKind::Directory),
                        after: None,
                        exhausted: false,
                        jobs: 0,
                    });
                    next_folder += 1;
                    continue;
                }
                leaves.push(Leaf {
                    rel,
                    value,
                    prior,
                    length: 0,
                });
            }
            // the folders exist before anything below them is written
            folders.flush()?;
        }
        frame.jobs += intake.leaves(frame.id, leaves, &cached)?;
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    intake.rest(&cached)?;
    Ok(counts)
}

impl PinnedSnapshot {
    /// The files and links directly in folder `folder` as jobs: their
    /// lengths in one demand, then each larger file as its own job and the
    /// whole files and links as one.
    pub(super) fn jobs(
        &self,
        folder: u64,
        mut leaves: Vec<Leaf>,
        lengths: &mut ReadCache,
    ) -> Result<Vec<Job>> {
        let roots: Vec<ObjectId> = leaves
            .iter()
            .filter(|leaf| leaf.value.kind == InodeKind::RegularFile)
            .map(|leaf| leaf.value.content_root)
            .collect();
        if !roots.is_empty() {
            let sizes = self
                .reader
                .lengths_with(lengths, &roots)
                .map_err(|error| lookup::content(error.object_demand()))?;
            for (leaf, length) in leaves
                .iter_mut()
                .filter(|leaf| leaf.value.kind == InodeKind::RegularFile)
                .zip(sizes)
            {
                leaf.length = length;
            }
        }
        let (mut whole, mut jobs) = (Vec::new(), Vec::new());
        for leaf in leaves {
            if leaf.value.kind == InodeKind::RegularFile && leaf.length >= self.whole_file_below {
                jobs.push(Job::Large { folder, leaf });
            } else {
                whole.push(leaf);
            }
        }
        if !whole.is_empty() {
            jobs.push(Job::Batch {
                folder,
                leaves: whole,
            });
        }
        Ok(jobs)
    }
}
