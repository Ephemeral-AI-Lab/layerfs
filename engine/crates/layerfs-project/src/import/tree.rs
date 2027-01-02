//! The tree of one Init, built from its rows.
//!
//! This module builds a real namespace through public C1 constructors and saves
//! it through public C2 operations. Symlink targets and regular files were
//! saved before, so the tree save here consumes only roots that are already
//! published. Nothing assumes a combined unpublished reader/sink that could
//! read an object this same operation is still producing. If the tree save
//! fails, the earlier objects may become unreferenced; that is the same bounded
//! ownership the ordinary save path has, and no cleanup is guessed.
//!
//! The rows hold every directory's names contiguously in name order and every
//! inode in serial order, so each directory and the inode table are streamed
//! straight into their sorted constructors. Each final count is the retained
//! bindings of that serial: one per entry plus one per host alias. No
//! whole-namespace update, count array or content map is built.
//!
//! Every serial is assigned by Init from one reservation the C5 catalog
//! consumed before this function was called. No caller supplies a serial, and no
//! scope is imported: the scope arrives as a checked C1 value.

use crate::error::{content, storage, ProjectError as Failure};
use crate::import::{
    git_index::{GitIndexes, Written},
    observe::ImportProgress,
    rows::Rows,
    run::begin_save,
};
use layerfs_content::filesystem::root::{profile_id, FilesystemRoot};
use layerfs_content::filesystem::tree::directory::update::{build_directory, empty_directory};
use layerfs_content::filesystem::tree::inode::update::build_table;
use layerfs_content::filesystem::{FilesystemObjects, InodeScope, PathName};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{AuthenticatedObjects, FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{Save, Storage};
use std::{iter::Peekable, slice::Iter, time::Instant};

/// Builds the tree of `rows` and returns its root with the tree save still
/// open for its caller to finish. The git indexes come first: their serials
/// are known only now.
pub(crate) fn build_tree<'a>(
    store: &'a Storage,
    provider: &dyn AuthenticatedObjects,
    (scope, root_serial): (InodeScope, u64),
    rows: &mut Rows,
    indexes: GitIndexes,
    progress: &mut ImportProgress,
) -> Result<(ObjectId, Save<'a>), Failure> {
    root_serial
        .checked_add(u64::from(rows.len()))
        .filter(|end| *end <= i64::MAX as u64)
        .ok_or(Failure::Capacity)?;
    progress.tick()?;
    let save = begin_save(store)?;
    let written = indexes.save(root_serial, store, &save, progress)?;
    let built = {
        let mut sink = save.sink();
        let mut objects = FilesystemObjects::new(provider, &mut sink);
        directories(&mut objects, root_serial, rows, progress).and_then(|childless| {
            let serials = (scope, root_serial);
            table(&mut objects, serials, rows, childless, &written, progress)
        })
    };
    let root = match save.take_failure() {
        Some(error) => Err(storage(error)),
        None => built,
    }?;
    Ok((root, save))
}

/// Builds every directory that has names and notes its root. Answers whether
/// one has none.
fn directories(
    objects: &mut FilesystemObjects<'_>,
    root_serial: u64,
    rows: &mut Rows,
    progress: &mut ImportProgress,
) -> Result<bool, Failure> {
    let mut childless = false;
    for folder in 0..rows.folders() {
        let names = rows.children(folder).len();
        if names == 0 {
            childless = true;
            continue;
        }
        progress.tick()?;
        // A later name of a file binds the serial of its first.
        let bindings = rows.bindings(folder).map(|(name, position)| {
            PathName::from_bytes(name).map(|name| (name, root_serial + u64::from(position)))
        });
        let (root, _) = build_directory(objects, bindings).map_err(content)?;
        rows.set_root(rows.position(folder), root.0);
        progress.work.directory_bindings += names;
    }
    Ok(childless)
}

/// Streams every inode into the table, then emits the filesystem root.
/// `written` holds the root and time of each git index, in position order.
fn table(
    objects: &mut FilesystemObjects<'_>,
    (scope, root_serial): (InodeScope, u64),
    rows: &Rows,
    childless: bool,
    written: &[Written],
    progress: &mut ImportProgress,
) -> Result<ObjectId, Failure> {
    // A directory that bound nothing has the one canonical empty page.
    let empty = match childless {
        true => Some(empty_directory(objects).map_err(content)?.0),
        false => None,
    };
    progress.tick()?;
    let deadline = progress.deadline();
    let mut written = written.iter().peekable();
    let mut failure = None;
    let inodes = (0..rows.len())
        .filter(|position| rows.first(*position) == *position)
        .map_while(|position| {
            let value = match Instant::now() >= deadline {
                true => Err(Failure::Deadline),
                false => inode(rows, position, empty, &mut written),
            };
            match value {
                Ok(value) => Some(Ok((root_serial + u64::from(position), value))),
                Err(error) => {
                    failure = Some(error);
                    None
                }
            }
        });
    let built = build_table(objects, inodes);
    if let Some(error) = failure {
        return Err(error);
    }
    let (table, _) = built.map_err(content)?;
    let root = FilesystemRoot::new(profile_id(), scope, root_serial, table).map_err(content)?;
    let object = FinalizedObject::new(ObjectRole::FilesystemRoot, root.encode().map_err(content)?)
        .map_err(content)?
        .with_references(vec![table]);
    objects.emit(object).map_err(content)
}

/// The inode of the entry at `position`, the first name of what it holds.
fn inode(
    rows: &Rows,
    position: u32,
    empty: Option<ObjectId>,
    written: &mut Peekable<Iter<'_, Written>>,
) -> Result<InodeValue, Failure> {
    let entry = rows.entry(position);
    let mut metadata = entry.metadata();
    let mut count = u64::from(position != 0);
    let mut root = rows.root_of(position);
    match entry.kind {
        InodeKind::Directory => root = root.or(empty),
        InodeKind::Symlink => {}
        InodeKind::RegularFile => {
            count += u64::from(rows.later(position));
            if let Some(index) = written.next_if(|index| index.position == u64::from(position)) {
                metadata.mtime_seconds = index.mtime_seconds;
                metadata.mtime_nanoseconds = index.mtime_nanoseconds;
                root = Some(index.root);
            }
        }
    }
    Ok(InodeValue {
        kind: entry.kind,
        namespace_ref_count: count,
        content_root: root.ok_or(Failure::Inconsistent("an entry was not saved"))?,
        metadata_root: InodeMetadata::Inline(metadata),
    })
}
