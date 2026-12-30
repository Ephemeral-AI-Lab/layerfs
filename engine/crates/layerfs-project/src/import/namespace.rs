//! Production namespace initialization from backed acquisition order.
//!
//! This module builds a real namespace through public C1 constructors and saves
//! it through public C2 operations. Attribute trees and symlink targets were
//! saved while the source was scanned and regular files after it, so the tree
//! save here consumes only roots that are already published. Nothing assumes a
//! combined unpublished reader/sink that could read an object this same
//! operation is still producing. If the tree save fails, the earlier objects
//! may become unreferenced; that is the same bounded ownership the ordinary
//! save path has, and no cleanup is guessed.
//!
//! The backing supplies every directory's bindings contiguously in name order
//! and every inode in serial order, so each directory and the inode table are
//! streamed straight into their sorted constructors through one read window.
//! Each final count is the retained bindings of that serial: one per entry plus
//! one per host alias. No whole-namespace update, count array or content map
//! is resident.
//!
//! Every serial is assigned by Init from one reservation the C5 catalog
//! consumed before this function was called. No caller supplies a serial, and no
//! scope is imported: the scope arrives as a checked C1 value.

use crate::backing::Backing;
use crate::error::ProjectError as Failure;
use crate::error::{content, malformed, storage};
use crate::import::observe::InitCounters;
use crate::import::Host;
use crate::scan::Scanned;
use layerfs_content::filesystem::root::{profile_id, FilesystemRoot};
use layerfs_content::filesystem::tree::directory::update::{build_directory, empty_directory};
use layerfs_content::filesystem::tree::inode::update::build_table;
use layerfs_content::filesystem::{FilesystemObjects, InodeScope, PathName};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{AuthenticatedObjects, FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::port::acquisition::WRITE_WINDOW_ROWS;
use layerfs_storage::{Save, Storage};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// One bounded progress byte on a long host import, separate from result data.
pub(crate) struct ImportProgress {
    deadline: Instant,
    stop: Option<Arc<AtomicBool>>,
    pub(crate) work: crate::NamespaceWork,
    /// Live counts a caller may read while Init runs.
    pub(crate) counters: Arc<InitCounters>,
}
impl ImportProgress {
    pub fn observed_with_stop(
        deadline: Instant,
        stop: Option<Arc<AtomicBool>>,
        counters: Arc<InitCounters>,
    ) -> Self {
        Self {
            deadline,
            stop,
            work: crate::NamespaceWork::default(),
            counters,
        }
    }
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    pub fn stop(&self) -> Option<&Arc<AtomicBool>> {
        self.stop.as_ref()
    }
    pub fn tick(&mut self) -> Result<(), Failure> {
        if self
            .stop
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            return Err(Failure::History(layerfs_history::HistoryError::Stopped));
        }
        if Instant::now() >= self.deadline {
            return Err(Failure::Deadline);
        }
        Ok(())
    }
}

/// One index file as imported: its position, content root and modification
/// time.
pub(crate) struct Written {
    pub position: u64,
    pub root: ObjectId,
    pub mtime_seconds: i64,
    pub mtime_nanoseconds: u32,
}

/// Builds one logical namespace and returns its root with the tree save still
/// open, so the caller removes working state before anything is published. The
/// git indexes come first: their serials are known only now.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_namespace<'a>(
    store: &'a Storage,
    provider: &dyn AuthenticatedObjects,
    scope: InodeScope,
    root_serial: u64,
    scanned: &Scanned,
    backing: &Backing<'_>,
    host: Host,
    progress: &mut ImportProgress,
) -> Result<(ObjectId, Save<'a>), Failure> {
    root_serial
        .checked_add(scanned.entries)
        .filter(|end| *end <= i64::MAX as u64)
        .ok_or(Failure::Capacity)?;
    progress.tick()?;
    #[cfg(windows)]
    host.check_directories(backing, progress)?;
    let save = store.begin_save().map_err(storage)?.publishing_in_flights();
    #[cfg(unix)]
    let written = host.save(root_serial, store, &save, progress)?;
    // Windows imports Git index bytes verbatim.
    #[cfg(windows)]
    let written = [];
    let built = {
        let mut sink = save.sink();
        let mut objects = FilesystemObjects::new(provider, &mut sink);
        directories(&mut objects, root_serial, backing, progress).and_then(|()| {
            let serials = (scope, root_serial);
            table(&mut objects, serials, scanned, backing, &written, progress)
        })
    };
    let root = match save.take_failure() {
        Some(error) => Err(storage(error)),
        None => built,
    }?;
    Ok((root, save))
}

/// Streams every directory's bindings into its constructor and records its root.
fn directories(
    objects: &mut FilesystemObjects<'_>,
    root_serial: u64,
    backing: &Backing<'_>,
    progress: &mut ImportProgress,
) -> Result<(), Failure> {
    let mut entries = backing.bindings();
    let mut roots: Vec<(u64, ObjectId)> = Vec::new();
    // Entry zero is the root; every later entry is one binding of its parent.
    let root = entries.next()?.ok_or_else(malformed)?;
    if root.key.parent.is_some() || root.position != 0 {
        return Err(malformed());
    }
    while let Some(parent) = entries.peek()?.map(|entry| entry.key.parent) {
        let parent = parent.ok_or_else(malformed)?;
        progress.tick()?;
        let mut failure = None;
        let mut bound = 0usize;
        let bindings = std::iter::from_fn(|| {
            let mut next = || -> Result<Option<(Vec<u8>, u64)>, Failure> {
                let same = |held: Option<u64>| held == Some(parent);
                if entries.peek()?.is_none_or(|entry| !same(entry.key.parent)) {
                    return Ok(None);
                }
                let Some(entry) = entries.next()? else {
                    return Ok(None);
                };
                // A later host path binds the serial of its identity's first.
                Ok(Some((
                    entry.key.name,
                    entry.canonical.unwrap_or(entry.position),
                )))
            };
            match next() {
                Ok(binding) => {
                    let (name, id) = binding?;
                    bound += 1;
                    Some(PathName::from_bytes(&name).map(|name| (name, root_serial + id)))
                }
                Err(error) => {
                    failure = Some(error);
                    None
                }
            }
        });
        let built = build_directory(objects, bindings);
        if let Some(error) = failure {
            return Err(error);
        }
        roots.push((parent, built.map_err(content)?.0 .0));
        progress.work.directory_bindings += bound;
        if roots.len() == WRITE_WINDOW_ROWS {
            backing.set_directory_roots(&mut roots)?;
        }
    }
    backing.set_directory_roots(&mut roots)
}

/// Streams every inode into the table, then emits the filesystem root.
/// `written` holds the root and time of each git index, in position order.
fn table(
    objects: &mut FilesystemObjects<'_>,
    (scope, root_serial): (InodeScope, u64),
    scanned: &Scanned,
    backing: &Backing<'_>,
    written: &[Written],
    progress: &mut ImportProgress,
) -> Result<ObjectId, Failure> {
    // A directory that bound nothing has the one canonical empty page.
    let empty = if scanned.childless {
        Some(empty_directory(objects).map_err(content)?.0)
    } else {
        None
    };
    progress.tick()?;
    let mut entries = backing.entries();
    let mut files = backing.file_roots();
    let mut written = written.iter().peekable();
    let mut failure = None;
    // Entries stream by key; acquisition order makes that position order too.
    let mut expected = 0u64;
    let deadline = progress.deadline();
    let rows = std::iter::from_fn(|| {
        let mut next = || -> Result<Option<(u64, InodeValue)>, Failure> {
            loop {
                let Some(entry) = entries.next()? else {
                    return Ok(None);
                };
                if entry.position != expected {
                    return Err(malformed());
                }
                expected += 1;
                if Instant::now() >= deadline {
                    return Err(Failure::Deadline);
                }
                let id = entry.position;
                let mut metadata = entry.metadata;
                let mut count = u64::from(id != 0);
                let content_root = match entry.kind {
                    InodeKind::Directory => entry.content_root.or(empty),
                    InodeKind::Symlink => entry.content_root,
                    InodeKind::RegularFile => {
                        if entry.canonical.ok_or_else(malformed)? != id {
                            continue;
                        }
                        let file = files.next()?.filter(|file| file.position == id);
                        let file = file.ok_or_else(malformed)?;
                        count += file.aliases;
                        match written.next_if(|index| index.position == id) {
                            Some(index) => {
                                metadata.mtime_seconds = index.mtime_seconds;
                                metadata.mtime_nanoseconds = index.mtime_nanoseconds;
                                Some(index.root)
                            }
                            None => file.root,
                        }
                    }
                };
                return Ok(Some((
                    root_serial + id,
                    InodeValue {
                        kind: entry.kind,
                        namespace_ref_count: count,
                        content_root: content_root.ok_or_else(malformed)?,
                        metadata_root: InodeMetadata::Inline(metadata),
                    },
                )));
            }
        };
        match next() {
            Ok(row) => row.map(Ok),
            Err(error) => {
                failure = Some(error);
                None
            }
        }
    });
    let built = build_table(objects, rows);
    if let Some(error) = failure {
        return Err(error);
    }
    let (table, _) = built.map_err(content)?;
    if expected != scanned.entries || files.next()?.is_some() {
        return Err(malformed());
    }
    let root = FilesystemRoot::new(profile_id(), scope, root_serial, table).map_err(content)?;
    let object = FinalizedObject::new(ObjectRole::FilesystemRoot, root.encode().map_err(content)?)
        .map_err(content)?
        .with_references(vec![table]);
    objects.emit(object).map_err(content)
}
