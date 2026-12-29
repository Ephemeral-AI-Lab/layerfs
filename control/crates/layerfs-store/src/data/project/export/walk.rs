//! The pinned snapshot and its depth-first walk, encoded as bounded
//! `tree::Record` parts for the writer (here or in a worker).
use crate::data::project::init::tree::{header, Record};
use layerfs_content::compare::{bytes::same_content, memo::Memo};
use layerfs_content::file::FileView;
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::{
    name::{path::PathName, symlink::SymlinkTarget},
    tree::{
        attribute::{read_portable, AttributeReadWork, PortableMetadata},
        directory::read::{list_after, lookup as lookup_name, lookup_many, DirectoryReadWork},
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
use layerfs_store_service::filesystem::cache::Cached;
use layerfs_store_service::filesystem::tree::visibility::Visibility;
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

/// Directory entries read per B-tree page wave.
const DIRECTORY_WINDOW: usize = 64;
const DIRECTORY_BYTES: usize = 8192;

pub(super) struct PinnedSnapshot {
    reader: std::sync::Arc<StorePorts>,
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
    start: Start,
    /// Single-file export opens the file for the progress total. Move that
    /// same authenticated view into the stream before writing its metadata.
    file: Option<FileView>,
}

/// The entry an export starts from.
struct Start {
    /// Its path relative to the root, without the leading `/`: empty for
    /// the root. Hidden-path checks below it join this prefix.
    prefix: Vec<u8>,
    value: InodeValue,
    /// The comparison tree's entry at the same path, when there is one.
    prior: Option<InodeValue>,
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
    let mut file = None;
    let total = match value.kind {
        _ if prefix.is_empty() => Some(logical),
        InodeKind::Directory => None,
        InodeKind::Symlink => Some(0),
        InodeKind::RegularFile => {
            let view = open_file(objects, &value)?;
            let len = view.logical_len();
            file = Some(view);
            Some(len)
        }
    };
    Ok(PinnedSnapshot {
        reader,
        label,
        node: node_text(node),
        root: hex(root.as_bytes()),
        total,
        tree,
        visibility,
        comparison,
        file,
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
        let serial = lookup_name(reader, DirectoryRoot(value.content_root), &name)
            .map_err(lookup::content)?;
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

struct DirFrame {
    rel: Vec<u8>,
    value: InodeValue,
    prior: Option<InodeValue>,
    after: Option<PathName>,
    pending: std::vec::IntoIter<Child>,
    exhausted: bool,
}

struct Child {
    name: PathName,
    value: Option<InodeValue>,
    prior: Option<InodeValue>,
}

impl Comparison {
    fn children(
        &self,
        reader: &dyn AuthenticatedObjects,
        prior: InodeValue,
        current: InodeValue,
        bindings: &[(PathName, u64)],
        mut found: Vec<u64>,
    ) -> Result<Vec<Option<InodeValue>>> {
        // Equal bindings share serials, not inode values. Read the prior
        // table and check the entire window before emitting any entry.
        if prior.content_root == current.content_root {
            let values = self.tree.values(reader, &found).map_err(lookup::content)?;
            if values.iter().any(Option::is_none) {
                return Err(lookup::failed("missing comparison inode"));
            }
            return Ok(values);
        }
        let names: Vec<_> = bindings.iter().map(|(name, _)| name.clone()).collect();
        let serials = lookup_many(
            reader,
            DirectoryRoot(prior.content_root),
            &names,
            &mut DirectoryReadWork::default(),
        )
        .map_err(lookup::content)?;
        drop(names);
        found.clear();
        found.extend(serials.iter().flatten().copied());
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

/// Walks the pinned snapshot depth-first through `Cached` + `Memo`, encoding
/// `tree::Record`s into bounded parts and passing each part to `on_part`.
pub(super) fn stream_snapshot(
    pinned: &mut PinnedSnapshot,
    on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<Counts> {
    let cached = Cached::new(&pinned.reader)?;
    let memo = Memo::new(&cached);
    let file = pinned.file.take();
    let start = &pinned.start;
    let mut part = Vec::with_capacity(PART_LIMIT.min(256 << 10));
    let mut counts = Counts::default();
    if let Some(name) = pinned.entry() {
        // one file or symlink: written under its own name in staging
        let leaf = Leaf {
            rel: name,
            value: &start.value,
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
    let mut stack = vec![DirFrame {
        rel: Vec::new(),
        value: start.value,
        prior: start
            .prior
            .filter(|entry| entry.kind == InodeKind::Directory),
        after: None,
        pending: Vec::new().into_iter(),
        exhausted: false,
    }];

    while let Some(frame) = stack.last_mut() {
        if frame.pending.len() == 0 && !frame.exhausted {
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
                    comparison.children(&memo, directory, frame.value, &page.entries, serials)?
                }
                _ => Vec::new(),
            };
            let prior = prior.into_iter().chain(std::iter::repeat(None));
            frame.pending = page
                .entries
                .into_iter()
                .zip(values)
                .zip(prior)
                .map(|(((name, _), value), prior)| Child { name, value, prior })
                .collect::<Vec<_>>()
                .into_iter();
        }
        let Some(Child { name, value, prior }) = frame.pending.next() else {
            let finished = stack.pop().expect("active directory frame");
            emit_meta(
                &memo,
                &finished.rel,
                &finished.value,
                None,
                &mut part,
                on_part,
            )?;
            continue;
        };
        let value = value.ok_or_else(|| lookup::failed("missing bound inode"))?;
        let mut rel = Vec::with_capacity(frame.rel.len() + 1 + name.as_bytes().len());
        rel.extend_from_slice(&frame.rel);
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(name.as_bytes());
        // A hidden entry is omitted; a hidden directory's subtree with it, as
        // the read surface omits it and the marker hides everything below it.
        let mut prefixed;
        let full = if start.prefix.is_empty() {
            rel.as_slice()
        } else {
            prefixed = Vec::with_capacity(start.prefix.len() + 1 + rel.len());
            prefixed.extend_from_slice(&start.prefix);
            prefixed.push(b'/');
            prefixed.extend_from_slice(&rel);
            prefixed.as_slice()
        };
        if pinned.visibility.hidden_relative(full).is_some() {
            continue;
        }
        let prior = prior.filter(|_| {
            pinned
                .comparison
                .as_ref()
                .is_some_and(|comparison| comparison.visibility.hidden_relative(full).is_none())
        });
        if value.kind == InodeKind::Directory {
            counts.directories += 1;
            push_record(Record::Directory { path: &rel }, &mut part, on_part)?;
            stack.push(DirFrame {
                rel,
                value,
                prior: prior.filter(|entry| entry.kind == InodeKind::Directory),
                after: None,
                pending: Vec::new().into_iter(),
                exhausted: false,
            });
            continue;
        }
        let leaf = Leaf {
            rel: &rel,
            value: &value,
            prior,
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
    flush_part(&mut part, on_part)?;
    Ok(counts)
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
    emit_entry_meta(pinned, memo, rel, value, prior, part, on_part)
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

fn emit_entry_meta(
    pinned: &PinnedSnapshot,
    reader: &dyn AuthenticatedObjects,
    rel: &[u8],
    value: &InodeValue,
    prior: Option<InodeValue>,
    part: &mut Vec<u8>,
    on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let time = pinned
        .comparison
        .as_ref()
        .map(|comparison| comparison.file_time(reader, value, prior))
        .transpose()?;
    emit_meta(reader, rel, value, time, part, on_part)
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
