//! A copy of a path as another Branch or Commit holds it (`file.cp` with
//! `at`). The Branch, `main` or Commit `at` names is resolved once, before
//! the copy reads anything, to the one Commit it stands at: the path and
//! everything under it are read from that Commit's immutable tree, so a
//! Branch that moves while the call runs cannot tear the copy.
//!
//! The bytes are read from the Store inside the call and written to the
//! call's private Workspace; none pass through the caller. The Commit that
//! follows chunks and names them as any write's, so content the Store
//! already holds is stored once. The overlay has no operation that binds a
//! committed content object to a new inode, so the bytes are written, as a
//! copy within the Workspace writes them.
use super::mutation::{Mutation, Result};
use super::recursive::exists;
use crate::filesystem::path::too_long_below;
use crate::filesystem::root::{self, Snap};
use crate::filesystem::tree::visibility::{self, Visibility};
use crate::filesystem::tree::walk::Walker;
use crate::history::resolve::{self, Named};
use crate::lookup::{self as args, node_text, short};
use crate::store::{Store, StorePorts};
use layerfs_content::compare::memo::Memo;
use layerfs_content::file::FileView;
use layerfs_content::filesystem::limits::MAXIMUM_PATH_BYTES;
use layerfs_content::filesystem::tree::attribute::{read_portable, AttributeReadWork};
use layerfs_content::filesystem::tree::entries::EntryFacts;
use layerfs_content::filesystem::SymlinkTarget;
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_content::{AuthenticatedObjects, ContentError};
use layerfs_history::LayerStackRecord;
use layerfs_overlay::IndexedOperationRecordScope;
use layerfs_vfs::Operation;
use std::borrow::Cow;
use std::sync::Arc;

/// The tree a copy reads from: one Commit's, with the project's markers
/// as they stood at it.
pub struct Tree {
    reader: Arc<StorePorts>,
    snap: Snap,
    visibility: Visibility,
}

impl Tree {
    /// The Commit `at` stands at now: `main`, a Branch name, else a Commit
    /// id or a prefix of 8 or more characters, refused as `commit.diff`
    /// refuses its references (`NoSuchBranch`, `NoSuchCommit`).
    pub fn open(store: &Arc<Store>, stack: &LayerStackRecord, at: &str) -> Result<Self> {
        let named = resolve::reference(store, stack, at)?;
        let node = named.node(stack);
        let reader = root::reader(store, stack);
        let mut snap = root::resolve(store, stack, &reader, &node_text(node))?;
        // a refusal names the reference as given, at the Commit it read
        snap.label = match named {
            Named::Node(_) => short(node),
            Named::Main | Named::Branch(_) => format!("{at}@{}", short(node)),
        };
        let visibility = Visibility::for_snap(store, &snap)?;
        Ok(Self {
            reader,
            snap,
            visibility,
        })
    }
}

/// The trees one call's copies with `at` read, each reference resolved
/// once, at its first copy: every copy from it reads the same Commit.
#[derive(Default)]
pub struct Sources {
    stack: Option<LayerStackRecord>,
    opened: Vec<(String, Tree)>,
}

impl Sources {
    /// The tree of reference `at` in `project`.
    pub fn get(&mut self, store: &Arc<Store>, project: &str, at: &str) -> Result<&Tree> {
        if let Some(index) = self.opened.iter().position(|(held, _)| held == at) {
            return Ok(&self.opened[index].1);
        }
        let stack = match self.stack.take() {
            Some(stack) => stack,
            None => args::project(store, project)?,
        };
        let tree = Tree::open(store, &stack, at);
        self.stack = Some(stack);
        self.opened.push((at.to_owned(), tree?));
        Ok(&self.opened.last().expect("just opened").1)
    }
}

/// A file's permission bits as its metadata records them.
fn mode(reader: &dyn AuthenticatedObjects, entry: &EntryFacts) -> Result<u32> {
    let metadata = read_portable(
        reader,
        entry.value.metadata_root,
        entry.value.kind,
        &mut AttributeReadWork::default(),
    );
    Ok(metadata.map_err(args::content)?.mode)
}

/// A regular file's content, its root read and classified once.
fn open(reader: &dyn AuthenticatedObjects, entry: &EntryFacts) -> Result<FileView> {
    let view = crate::telemetry::timed("files.copy", |timing| {
        FileView::open(reader, entry.value.content_root, timing.child("open"))
    });
    view.map_err(args::content)
}

/// One window of `file` from `offset`, at most an overlay read window.
fn window<'a>(
    reader: &dyn AuthenticatedObjects,
    file: &'a FileView,
    offset: u64,
) -> Result<Cow<'a, [u8]>> {
    let end = file
        .logical_len()
        .min(offset + layerfs_overlay::READ_WINDOW as u64);
    crate::telemetry::timed("files.copy", |timing| {
        timing.child("read").run(|scope| {
            if let Some(body) = file.whole_file_bytes()? {
                return body
                    .get(offset as usize..end as usize)
                    .map(Cow::Borrowed)
                    .ok_or(ContentError::InvalidRecord("whole-file range"));
            }
            let mut bytes = Vec::with_capacity((end - offset) as usize);
            file.read_range(reader, offset..end, &mut bytes, scope)?;
            Ok(Cow::Owned(bytes))
        })
    })
    .map_err(args::content)
}

impl Mutation<'_> {
    /// Copies the entry at `from` in `source` to `to`, a folder with
    /// everything in it that is not hidden there. A path `source` does not
    /// hold is refused `NoSuchPath` naming it, a hidden one `Removed`. An
    /// existing `to` is refused `Exists` unless `overwrite`: a file copied
    /// onto a file is refilled in place, anything else is removed first.
    pub fn copy_at(
        &mut self,
        source: &Tree,
        from: &str,
        to: &str,
        index: u64,
        overwrite: bool,
    ) -> Result<()> {
        let reader = &*source.reader;
        let memo = Memo::new(reader);
        let found = visibility::checked(&memo, &source.snap, from, &source.visibility)?;
        let top = root::found(&source.snap, from, found)?;
        let existing = self.optional(to)?;
        if existing.is_some() && !overwrite {
            return Err(exists(to));
        }
        if let Some(target) = self.displace(to, existing, top.value.kind)? {
            let file = open(reader, &top)?;
            let length = file.logical_len();
            let read = |_: &Self, offset| window(reader, &file, offset);
            return self.refill(&target, mode(reader, &top)?, length, read);
        }
        if self.create_parents {
            self.write_parent(to)?;
        }
        self.linking(index, |mutation, scope| {
            mutation.place(reader, &top, to, scope)?;
            if top.value.kind != InodeKind::Directory {
                return Ok(());
            }
            let mut walk = Walker::from_entry(memo, &source.snap, from, top, None);
            let hidden = |path: &str| source.visibility.hidden(path).is_some();
            let prefix = if from == "/" { 0 } else { from.len() };
            let growth = to.len().saturating_sub(prefix);
            while let Some((mut path, entry)) = walk.next_leaving(&hidden)? {
                // The walker keeps its own source path for descent. Reuse
                // this one after visibility, keeping the slash below root.
                let target_len = path.len() - prefix + to.len();
                if target_len > MAXIMUM_PATH_BYTES {
                    return Err(too_long_below(to, target_len));
                }
                path.reserve_exact(growth);
                path.replace_range(..prefix, to);
                mutation.place(reader, &entry, &path, scope)?;
            }
            Ok(())
        })
    }

    /// Makes the copy of one committed entry at `to`, whose parent exists: a
    /// folder (empty), a symbolic link, or a file with its bytes; a second
    /// name of one file links to its first copy.
    fn place(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        entry: &EntryFacts,
        to: &str,
        scope: IndexedOperationRecordScope,
    ) -> Result<()> {
        let (parent, name) = self.parent(to)?;
        let kind = entry.value.kind;
        let linked = kind == InodeKind::RegularFile && entry.value.namespace_ref_count > 1;
        if linked {
            if let Some(serial) = self.copied(scope, entry.serial)? {
                self.apply(Operation::Link {
                    serial,
                    parent,
                    name,
                })?;
                return Ok(());
            }
        }
        let operation = match kind {
            InodeKind::Directory => Operation::Mkdir {
                parent,
                name,
                mode: mode(reader, entry)?,
            },
            InodeKind::RegularFile => Operation::Create {
                parent,
                name,
                mode: mode(reader, entry)?,
            },
            InodeKind::Symlink => Operation::Symlink {
                parent,
                name,
                target: (reader.read_canonical(entry.value.content_root))
                    .and_then(|canonical| SymlinkTarget::decode(&canonical))
                    .map_err(args::content)?,
            },
        };
        let copied = self
            .apply(operation)?
            .ok_or_else(|| args::failed("copy inode"))?;
        if kind == InodeKind::RegularFile {
            let file = open(reader, entry)?;
            let mut offset = 0;
            while offset < file.logical_len() {
                let bytes = window(reader, &file, offset)?;
                if bytes.is_empty() {
                    return Err(args::failed("copy shortened"));
                }
                self.write_at(copied.serial, offset, &bytes)?;
                offset += bytes.len() as u64;
            }
            if linked {
                self.remember(scope, entry.serial, copied.serial)?;
            }
        }
        Ok(())
    }
}
