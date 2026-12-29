//! A fresh Windows project starts with one verified empty local folder.
//! No scan or acquisition rows are needed for a single directory. Use
//! the same inode allocation, canonical pages, Save and history publication.
use crate::{
    store::AddRequest, InitCounters, InitRequest, InitStep, NamespaceWork, ProjectError as Error,
    ProjectResult as Result, SourceRefusal,
};
use layerfs_content::filesystem::{
    root::{profile_id, FilesystemRoot},
    scope_for_seed,
    tree::{
        attribute::PortableMetadata, directory::update::empty_directory, inode::update::build_table,
    },
    FilesystemObjects,
};
use layerfs_content::{
    inode_leaf::{InodeKind, InodeMetadata, InodeValue},
    ContentResult, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_history::{HistoryCatalog, HistoryError, ReserveRequest};
use layerfs_os::windows_store::Store;
use layerfs_persistence::StoreSelection;
use layerfs_storage::Storage;
use std::{
    fs::{self, File},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Instant, UNIX_EPOCH},
};

pub(crate) struct Empty {
    _store: Store,
    folders: Vec<File>,
    metadata: PortableMetadata,
}

fn check(deadline: Instant, stop: Option<&AtomicBool>) -> Result<()> {
    if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(Error::History(HistoryError::Stopped));
    }
    if Instant::now() >= deadline {
        return Err(Error::Deadline);
    }
    Ok(())
}

fn empty(path: &Path, folders: &[File]) -> Result<PortableMetadata> {
    let dir = folders.last().ok_or(Error::Unsupported)?;
    let before = dir.metadata()?.modified()?;
    if fs::read_dir(path)?.next().transpose()?.is_some() {
        return Err(Error::Unsupported);
    }
    let facts = dir.metadata()?;
    if !facts.is_dir() || facts.modified()? != before {
        return Err(Error::refused(SourceRefusal::Changed, path));
    }
    let stamp = before
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::refused(SourceRefusal::Mtime, path))?;
    Ok(PortableMetadata {
        mode: 0o755,
        mtime_seconds: i64::try_from(stamp.as_secs())
            .map_err(|_| Error::refused(SourceRefusal::Mtime, path))?,
        mtime_nanoseconds: stamp.subsec_nanos(),
    })
}

impl Empty {
    pub(crate) fn open(request: &AddRequest) -> Result<Self> {
        check(request.deadline, None)?;
        let StoreSelection::Sqlite(config) = &request.store else {
            return Err(Error::Unsupported);
        };
        let store = Store::open(&config.path)?;
        let folders =
            store
                .pin_init_source(&request.source)
                .map_err(|error| match error.kind() {
                    std::io::ErrorKind::InvalidInput => Error::Unsupported,
                    _ => Error::Io(error),
                })?;
        let source = fs::canonicalize(&request.source)?;
        let parent = fs::canonicalize(config.path.parent().ok_or(Error::Unsupported)?)?;
        if parent.starts_with(&source) || source.starts_with(&parent) {
            return Err(Error::BackingInsideSource);
        }
        let metadata = empty(&request.source, &folders)?;
        Ok(Self {
            _store: store,
            folders,
            metadata,
        })
    }

    pub(super) fn build(
        &self,
        store: &Storage,
        catalog: &dyn HistoryCatalog,
        request: &InitRequest<'_>,
        op: [u8; 16],
        stop: Option<&AtomicBool>,
        counters: &InitCounters,
    ) -> Result<(ObjectId, u64, u64, u64, NamespaceWork)> {
        let tick = || check(request.deadline, stop);
        tick()?;
        counters.entry();
        counters.step(InitStep::Tree);
        let serial = catalog
            .reserve_inodes(&ReserveRequest {
                scope: scope_for_seed(request.scope_seed).object(),
                count: 1,
            })
            .map_err(|e| {
                Error::History(e.with_unknown(super::run::init_unknown_state(
                    request.name.as_str(),
                    Some(op),
                )))
            })?
            .start;
        tick()?;
        let reader = store.reader().map_err(Error::Storage)?;
        let save = store.begin_save().map_err(Error::Storage)?;
        let built = {
            let mut sink = save.sink();
            let mut objects = FilesystemObjects::new(&reader, &mut sink);
            root(&mut objects, request.scope_seed, serial, self.metadata)
        };
        if let Some(error) = save.take_failure() {
            return Err(Error::Storage(error));
        }
        let root = built.map_err(Error::Content)?;
        tick()?;
        counters.step(InitStep::Publish);
        save.finish().map_err(Error::Storage)?;
        if empty(request.source, &self.folders)? != self.metadata {
            return Err(Error::refused(SourceRefusal::Changed, request.source));
        }
        tick()?;
        Ok((root, serial, 1, 0, NamespaceWork::default()))
    }
}

fn root(
    objects: &mut FilesystemObjects<'_>,
    seed: [u8; 32],
    serial: u64,
    metadata: PortableMetadata,
) -> ContentResult<ObjectId> {
    let value = InodeValue {
        kind: InodeKind::Directory,
        namespace_ref_count: 0,
        content_root: empty_directory(objects)?.0,
        metadata_root: InodeMetadata::Inline(metadata),
    };
    let (table, _) = build_table(objects, std::iter::once(Ok((serial, value))))?;
    let root = FilesystemRoot::new(profile_id(), scope_for_seed(seed), serial, table)?;
    let object = FinalizedObject::new(ObjectRole::FilesystemRoot, root.encode()?)?
        .with_references(vec![table]);
    objects.emit(object)
}
