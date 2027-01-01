//! The pinned snapshot and its depth-first walk, encoded as bounded
//! `tree::Record` parts for the writer (here or in a worker). The walk is
//! taken a window of entries at a time; where a demand takes a round trip,
//! the files of a window are read together, on the call's one reader. The
//! records keep the walk's order, and a damaged object refuses where the
//! walk comes to it.
use crate::data::project::init::tree::{header, Record};
use layerfs_content::compare::bytes::same_content;
use layerfs_content::compare::memo::{Ahead, Memo};
use layerfs_content::file::FileView;
use layerfs_content::filesystem::tree::entries::{EntryFacts, TreeTable};
use layerfs_content::filesystem::{
    name::{path::PathName, symlink::SymlinkTarget},
    tree::{
        attribute::{read_portable, AttributeReadWork, PortableMetadata},
        directory::read::{lookup as lookup_name, lookup_directories, DirectoryReadWork},
        pages::DirectoryRoot,
    },
    FilesystemRootId,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{AuthenticatedObjects, ContentError};
use layerfs_history::NodeId;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_protocol::sdk::{hex, node_text, short};
use layerfs_store_service::filesystem::cache::{Cached, GATHERED, ROOTS};
use layerfs_store_service::filesystem::root::{Kind, Snap};
use layerfs_store_service::filesystem::tree::{visibility::Visibility, walk::Walker};
use layerfs_store_service::store::StorePorts;
use layerfs_store_service::StoreService;
use layerfs_store_service::{
    history::{resolve, saved, MAIN},
    lookup,
};
use layerfs_telemetry::timer::Timing;
use std::io::Write;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Maximum size of one streamed `tree::Record` part (`2 MiB`).
const PART_LIMIT: usize = 2 << 20;

/// Maximum size of one `Record::Write` piece (`256 KiB`).
const PIECE_LIMIT: usize = 256 << 10;

/// Smallest room left in a part worth filling before flushing (`64 KiB`).
const MIN_ROOM: usize = 64 << 10;

pub(super) struct PinnedSnapshot {
    reader: std::sync::Arc<StorePorts>,
    pub(super) snap: Snap,
    pub(super) node: String,
    pub(super) root: String,
    /// Where the export's `total` starts: the bytes the node's record counts
    /// (regular files once per inode, hidden ones included) for the whole
    /// tree, a file's length for one file, a symlink's 0, and none for a
    /// folder below the root (no record counts it; `total` follows `done`).
    pub(super) total: Option<u64>,
    /// §4.3: the pinned node's marker visibility. Hidden entries are omitted
    /// from the exported folder and from its counts.
    visibility: Visibility,
    comparison: Option<Comparison>,
    /// The exported entry: the root, or the one `path` names.
    start: Start,
    /// Single-file export opens the file for the progress total. Move that
    /// same authenticated view into the stream before writing its metadata.
    file: Option<FileView>,
}

/// The entry an export starts from.
struct Start {
    /// Its path relative to the root, without the leading `/`: empty for
    /// the root.
    prefix: Vec<u8>,
    entry: EntryFacts,
    /// The comparison tree's entry at the same path, when there is one.
    prior: Option<InodeValue>,
}

impl PinnedSnapshot {
    /// The exported entry's name when it is a file or symlink: the export
    /// writes that one entry, named so in staging, and places it as the
    /// destination. `None` for a folder, which becomes the destination.
    pub(super) fn entry(&self) -> Option<&[u8]> {
        (self.start.entry.value.kind != InodeKind::Directory).then(|| {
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
    let entry = if prefix.is_empty() {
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
                Some(root_entry(objects, &comparison.tree, "comparison")?.value)
            } else {
                entry_at(objects, &comparison.tree, &prefix)?.map(|entry| entry.value)
            }
        }
        _ => None,
    };
    let mut file = None;
    let total = match entry.value.kind {
        _ if prefix.is_empty() => Some(logical),
        InodeKind::Directory => None,
        InodeKind::Symlink => Some(0),
        InodeKind::RegularFile => {
            let view = open_file(objects, &entry.value)?;
            let len = view.logical_len();
            file = Some(view);
            Some(len)
        }
    };
    Ok(PinnedSnapshot {
        reader,
        node: node_text(node),
        root: hex(root.as_bytes()),
        total,
        snap: Snap {
            kind: match (at, branch == MAIN) {
                (Some(_), _) => Kind::Commit,
                (None, true) => Kind::Main,
                (None, false) => Kind::Branch,
            },
            label,
            node,
            root,
            tree,
            serial: visibility.serial(),
        },
        visibility,
        comparison,
        file,
        start: Start {
            prefix,
            entry,
            prior,
        },
    })
}

/// A tree's root entry, which must be a folder.
fn root_entry(
    reader: &dyn AuthenticatedObjects,
    tree: &TreeTable,
    what: &str,
) -> Result<EntryFacts> {
    let serial = tree.root_serial();
    let value = tree
        .value(reader, serial)
        .map_err(lookup::content)?
        .ok_or_else(|| lookup::failed(format!("missing {what} root inode")))?;
    if value.kind != InodeKind::Directory {
        return Err(lookup::failed(format!("{what} root is not a directory")));
    }
    Ok(EntryFacts { serial, value })
}

/// The entry at `relative` (a checked path without the leading `/`), one
/// lookup per component; `None` when a component is missing or a parent is
/// not a folder.
fn entry_at(
    reader: &dyn AuthenticatedObjects,
    tree: &TreeTable,
    relative: &[u8],
) -> Result<Option<EntryFacts>> {
    let mut entry = root_entry(reader, tree, "snapshot")?;
    for component in relative.split(|b| *b == b'/') {
        if entry.value.kind != InodeKind::Directory {
            return Ok(None);
        }
        let text = std::str::from_utf8(component)
            .map_err(|_| refused("InvalidInput", "`path` must be valid UTF-8"))?;
        let name = PathName::new(text).map_err(lookup::content)?;
        let serial = lookup_name(reader, DirectoryRoot(entry.value.content_root), &name)
            .map_err(lookup::content)?;
        let Some(serial) = serial else {
            return Ok(None);
        };
        let Some(value) = tree.value(reader, serial).map_err(lookup::content)? else {
            return Err(lookup::failed("missing bound inode"));
        };
        entry = EntryFacts { serial, value };
    }
    Ok(Some(entry))
}

#[derive(Default)]
pub(super) struct Counts {
    pub(super) files: u64,
    pub(super) directories: u64,
    pub(super) symlinks: u64,
    pub(super) bytes: u64,
}

/// One entry of a window, in the walk's order, with the comparison's entry
/// at its path.
struct Step {
    path: String,
    entry: EntryFacts,
    prior: Option<InodeValue>,
}

impl Step {
    fn is_folder(&self) -> bool {
        self.entry.value.kind == InodeKind::Directory
    }
}

/// A folder the walk is in: its metadata is written after its last entry.
struct Folder {
    path: String,
    value: InodeValue,
    /// The comparison's folder at its path.
    prior: Option<InodeValue>,
}

impl Folder {
    fn of(path: String, value: InodeValue, prior: Option<InodeValue>) -> Self {
        let prior = prior.filter(|entry| entry.kind == InodeKind::Directory);
        Self { path, value, prior }
    }

    fn holds(&self, path: &str) -> bool {
        (path.strip_prefix(self.path.trim_end_matches('/')))
            .is_some_and(|rest| rest.starts_with('/'))
    }
}

impl Comparison {
    /// Finds the comparison's entry at each of `steps`' paths. `open` holds
    /// the folders the walk is in before the first of them. A folder is
    /// found before what is under it, and all that wait for no other folder
    /// are found together, so the demands follow the depth of the window.
    fn find(
        &self,
        reader: &dyn AuthenticatedObjects,
        open: &[Folder],
        steps: &mut [Step],
    ) -> Result<()> {
        // each step's parent: a folder of `open`, or an earlier step
        let mut within: Vec<(&str, Parent)> = (open.iter().enumerate())
            .map(|(at, folder)| (folder.path.as_str(), Parent::Open(at)))
            .collect();
        let mut waiting = Vec::with_capacity(steps.len());
        for (at, step) in steps.iter().enumerate() {
            let parent = step.path.rfind('/').map_or("", |end| &step.path[..end]);
            while (within.last()).is_some_and(|(path, _)| path.trim_end_matches('/') != parent) {
                within.pop();
            }
            let (_, parent) =
                (within.last()).ok_or_else(|| lookup::failed("entry has no parent"))?;
            waiting.push((at, *parent));
            if step.is_folder() {
                within.push((&step.path, Parent::Step(at)));
            }
        }
        let mut found = vec![false; steps.len()];
        while !waiting.is_empty() {
            let (now, later): (Vec<_>, Vec<_>) = (waiting.into_iter())
                .partition(|(_, parent)| !matches!(parent, Parent::Step(at) if !found[*at]));
            waiting = later;
            // Equal bindings share serials, not inode values: the prior
            // table is read for them too.
            let (mut wanted, mut serials, mut names) = (Vec::new(), Vec::new(), Vec::new());
            for (at, parent) in now {
                found[at] = true;
                let (value, prior) = match parent {
                    Parent::Open(at) => (open[at].value, open[at].prior),
                    Parent::Step(at) => (steps[at].entry.value, steps[at].prior),
                };
                let Some(prior) = prior.filter(|entry| entry.kind == InodeKind::Directory) else {
                    continue;
                };
                wanted.push(at);
                if prior.content_root == value.content_root {
                    serials.push(Some(steps[at].entry.serial));
                    continue;
                }
                serials.push(None);
                let path = &steps[at].path;
                let name = PathName::new(&path[path.rfind('/').map_or(0, |end| end + 1)..]);
                let name = name.map_err(lookup::content)?;
                names.push((DirectoryRoot(prior.content_root), name));
            }
            let mut bound = lookup_directories(reader, &names, &mut DirectoryReadWork::default())
                .map_err(lookup::content)?
                .into_iter();
            let mut found = Vec::with_capacity(wanted.len());
            for (at, serial) in wanted.into_iter().zip(serials) {
                if let Some(serial) = serial.or_else(|| bound.next().flatten()) {
                    found.push((at, serial));
                }
            }
            let serials: Vec<u64> = found.iter().map(|(_, serial)| *serial).collect();
            let values = self
                .tree
                .values(reader, &serials)
                .map_err(lookup::content)?;
            for ((at, _), value) in found.into_iter().zip(values) {
                let value = value.ok_or_else(|| lookup::failed("missing comparison inode"))?;
                let step = &mut steps[at];
                step.prior = Some(value).filter(|_| self.visibility.hidden(&step.path).is_none());
            }
        }
        Ok(())
    }

    fn file_time(
        &self,
        reader: &dyn AuthenticatedObjects,
        value: &InodeValue,
        prior: Option<InodeValue>,
    ) -> Result<(i64, u32)> {
        if let Some(prior) = prior {
            let (equal, _) = Timing::disabled("export.compare", |timing| {
                same_content(reader, &prior, value, u64::MAX, timing.child("bytes"))
            });
            if equal.map_err(lookup::content)? {
                let meta = portable(reader, &prior)?;
                return Ok((meta.mtime_seconds, meta.mtime_nanoseconds));
            }
        }
        Ok(self.time)
    }
}

/// The folder that holds an entry of a window.
#[derive(Clone, Copy)]
enum Parent {
    /// One the walk was in before the window.
    Open(usize),
    /// An earlier entry of the window.
    Step(usize),
}

/// Walks the pinned snapshot depth-first through `Cached` + `Memo`, encoding
/// `tree::Record`s into bounded parts and passing each part to `on_part`.
///
/// A window holds at most [`GATHERED`] entries where a demand takes a round
/// trip (PostgreSQL), and its files and symlink targets are then read and
/// held a run at a time ([`Cached::runs`], at most 4 MiB); else it holds
/// [`ROOTS`], and each file is read as it is written. A damaged folder, here
/// or in the comparison, refuses after the entries before it are written.
pub(super) fn stream_snapshot(
    pinned: &mut PinnedSnapshot,
    on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<Counts> {
    let reader = pinned.reader.reading_ahead();
    let cached = Cached::new(&reader)?;
    let memo = Memo::new(&cached);
    let file = pinned.file.take();
    let start = &pinned.start;
    let mut part = Vec::with_capacity(PART_LIMIT.min(256 << 10));
    let mut counts = Counts::default();
    if let Some(name) = pinned.entry() {
        // one file or symlink: written under its own name in staging
        let leaf = Leaf {
            rel: name,
            value: &start.entry.value,
            prior: start.prior,
            file,
        };
        emit_leaf(
            pinned,
            &cached,
            &memo,
            leaf,
            &mut counts,
            &mut part,
            on_part,
        )?;
        flush_part(&mut part, on_part)?;
        return Ok(counts);
    }
    let top = format!("/{}", String::from_utf8_lossy(&start.prefix));
    // Records start just after the selected folder.
    let base = top.trim_end_matches('/').len() + 1;
    let rel = |path: &str| path.as_bytes().get(base..).unwrap_or_default().to_vec();
    let mut walker = Walker::from_entry(Memo::new(&cached), &pinned.snap, &top, start.entry, None);
    let mut size = ROOTS;
    if cached.wide() {
        (walker, size) = (walker.wide(), GATHERED);
    }
    let hidden = |path: &str| pinned.visibility.hidden(path).is_some();
    let mut open = vec![Folder::of(top, start.entry.value, start.prior)];
    let mut steps: Vec<Step> = Vec::new();
    let mut end = None;
    while end.is_none() || !steps.is_empty() {
        while steps.len() < size && end.is_none() {
            match walker.next_leaving(&hidden) {
                Ok(Some((path, entry))) => steps.push(Step {
                    path,
                    entry,
                    prior: None,
                }),
                Ok(None) => end = Some(Ok(())),
                Err(error) => end = Some(Err(error)),
            }
        }
        let mut take = steps.len();
        if let Some(comparison) = &pinned.comparison {
            // After a failure fewer, until it is the first entry's own. What
            // failed is not read again: `Ahead` has its failure recorded.
            while let Err(error) = comparison.find(&Ahead(&memo), &open, &mut steps[..take]) {
                if take < 2 {
                    return Err(error);
                }
                take /= 2;
            }
        }
        let contents: Vec<_> = (steps[..take].iter())
            .filter(|step| !step.is_folder())
            .map(|step| step.entry.value.content_root)
            .collect();
        let runs = cached.runs(&contents).map_err(lookup::content)?;
        let (mut runs, mut leaves) = (runs.into_iter().peekable(), 0);
        for step in steps.drain(..take) {
            while open.last().is_some_and(|folder| !folder.holds(&step.path)) {
                close(&memo, open.pop(), &rel, &mut part, on_part)?;
            }
            let path = rel(&step.path);
            if step.is_folder() {
                counts.directories += 1;
                push_record(Record::Directory { path: &path }, &mut part, on_part)?;
                open.push(Folder::of(step.path, step.entry.value, step.prior));
                continue;
            }
            if let Some(run) = runs.next_if(|run| run.start == leaves) {
                // one alone is read as it is written
                let held = if run.len() > 1 { run } else { 0..0 };
                cached.hold_each(&contents[held]).map_err(lookup::content)?;
            }
            leaves += 1;
            let leaf = Leaf {
                rel: &path,
                value: &step.entry.value,
                prior: step.prior,
                file: None,
            };
            emit_leaf(
                pinned,
                &cached,
                &memo,
                leaf,
                &mut counts,
                &mut part,
                on_part,
            )?;
        }
    }
    end.unwrap_or(Ok(()))?;
    while let Some(folder) = open.pop() {
        close(&memo, Some(folder), &rel, &mut part, on_part)?;
    }
    flush_part(&mut part, on_part)?;
    Ok(counts)
}

/// Writes the metadata of a folder whose entries are all written.
fn close(
    reader: &dyn AuthenticatedObjects,
    folder: Option<Folder>,
    rel: &dyn Fn(&str) -> Vec<u8>,
    part: &mut Vec<u8>,
    on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let folder = folder.ok_or_else(|| lookup::failed("entry has no parent"))?;
    emit_meta(
        reader,
        &rel(&folder.path),
        &folder.value,
        None,
        part,
        on_part,
    )
}

/// One file or symlink to write, with the comparison's entry at its path.
struct Leaf<'a> {
    rel: &'a [u8],
    value: &'a InodeValue,
    prior: Option<InodeValue>,
    file: Option<FileView>,
}

/// Writes one file or symlink and its metadata, and counts it.
fn emit_leaf(
    pinned: &PinnedSnapshot,
    cached: &dyn AuthenticatedObjects,
    memo: &dyn AuthenticatedObjects,
    leaf: Leaf<'_>,
    counts: &mut Counts,
    part: &mut Vec<u8>,
    on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let Leaf {
        rel,
        value,
        prior,
        file,
    } = leaf;
    match value.kind {
        InodeKind::Directory => return Err(lookup::failed("a folder is not a leaf")),
        InodeKind::Symlink => {
            counts.symlinks += 1;
            let canonical = memo
                .read_canonical(value.content_root)
                .map_err(lookup::content)?;
            let target = SymlinkTarget::decode(&canonical).map_err(lookup::content)?;
            push_record(
                Record::Link {
                    path: rel,
                    target: target.as_bytes(),
                },
                part,
                on_part,
            )?;
        }
        InodeKind::RegularFile => {
            counts.files += 1;
            let view = match file {
                Some(view) => view,
                None => open_file(cached, value)?,
            };
            counts.bytes += emit_file(cached, rel, view, part, on_part)?;
        }
    }
    let time = pinned
        .comparison
        .as_ref()
        .map(|comparison| comparison.file_time(memo, value, prior))
        .transpose()?;
    emit_meta(memo, rel, value, time, part, on_part)
}

fn portable(reader: &dyn AuthenticatedObjects, value: &InodeValue) -> Result<PortableMetadata> {
    read_portable(
        reader,
        value.metadata_root,
        value.kind,
        &mut AttributeReadWork::default(),
    )
    .map_err(lookup::content)
}

fn emit_meta(
    reader: &dyn AuthenticatedObjects,
    rel: &[u8],
    value: &InodeValue,
    time: Option<(i64, u32)>,
    part: &mut Vec<u8>,
    on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let meta = portable(reader, value)?;
    let (seconds, nanoseconds) = time.unwrap_or((meta.mtime_seconds, meta.mtime_nanoseconds));
    push_record(
        Record::Meta {
            path: rel,
            mode: meta.mode,
            seconds,
            nanoseconds,
            evidence: None,
        },
        part,
        on_part,
    )
}

fn open_file(reader: &dyn AuthenticatedObjects, value: &InodeValue) -> Result<FileView> {
    let canonical = reader
        .read_canonical(value.content_root)
        .map_err(lookup::content)?;
    FileView::from_canonical(value.content_root, canonical).map_err(lookup::content)
}

fn emit_file(
    reader: &dyn AuthenticatedObjects,
    rel: &[u8],
    view: FileView,
    part: &mut Vec<u8>,
    on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<u64> {
    let len = view.logical_len();
    if len == 0 {
        push_record(
            Record::Write {
                path: rel,
                offset: 0,
                bytes: &[],
            },
            part,
            on_part,
        )?;
        return Ok(0);
    }
    if let Some(payload) = view.whole_file_bytes().map_err(lookup::content)? {
        write_pieces(rel, 0, payload, part, on_part)?;
        return Ok(len);
    }
    let mut sink = PieceSink {
        rel,
        offset: 0,
        part,
        on_part,
        error: None,
    };
    let (read_res, _) = Timing::disabled("export.file.read", |scope| {
        view.read_range(reader, 0..len, &mut sink, scope)
    });
    if let Some(err) = sink.error {
        return Err(err);
    }
    read_res.map_err(|e| match e {
        ContentError::Io => refused("Failed", "writing exported file stream failed"),
        other => lookup::content(other),
    })?;
    Ok(len)
}

struct PieceSink<'a, 'b> {
    rel: &'a [u8],
    offset: u64,
    part: &'a mut Vec<u8>,
    on_part: &'a mut (dyn FnMut(&[u8]) -> Result<()> + 'b),
    error: Option<SdkRefusal>,
}

impl Write for PieceSink<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Err(err) = write_pieces(self.rel, self.offset, buf, self.part, self.on_part) {
            self.error = Some(err);
            return Err(std::io::Error::other("export sink failed"));
        }
        self.offset += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_pieces(
    rel: &[u8],
    mut offset: u64,
    mut bytes: &[u8],
    part: &mut Vec<u8>,
    on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let fixed = header(rel) + 8 + 4;
    while !bytes.is_empty() {
        let mut room = PART_LIMIT.saturating_sub(part.len() + fixed);
        if room < MIN_ROOM.min(bytes.len()) {
            flush_part(part, on_part)?;
            room = PART_LIMIT.saturating_sub(fixed);
        }
        let take = bytes.len().min(PIECE_LIMIT).min(room.max(1));
        let (piece, rest) = bytes.split_at(take);
        push_record(
            Record::Write {
                path: rel,
                offset,
                bytes: piece,
            },
            part,
            on_part,
        )?;
        offset += take as u64;
        bytes = rest;
    }
    Ok(())
}

fn push_record(
    record: Record<'_>,
    part: &mut Vec<u8>,
    on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    if !part.is_empty() && part.len() + record.size() > PART_LIMIT {
        flush_part(part, on_part)?;
    }
    record.encode(part);
    if part.len() >= PART_LIMIT {
        flush_part(part, on_part)?;
    }
    Ok(())
}

fn flush_part(part: &mut Vec<u8>, on_part: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
    if !part.is_empty() {
        on_part(part)?;
        part.clear();
    }
    Ok(())
}
