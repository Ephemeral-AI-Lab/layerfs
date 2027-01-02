//! One scan of the source folder into the rows of its Init.
//!
//! Positions are assigned breadth first with each directory's children in name
//! byte order, so a parent's children are contiguous and ordered. A name is
//! checked as it is read. A link's target is read, and saved, once its folder
//! is ordered: it belongs to the entry's position, and is not kept.
use crate::error::{content, ProjectError as Failure, SourceRefusal};
use crate::import::{
    git_index::GitIndexes, observe::ImportProgress, rows::Rows, source::read_link, stamp::Stamp,
};
use layerfs_content::filesystem::name::symlink::{emit_symlink, SymlinkTarget};
use layerfs_content::filesystem::FilesystemObjects;
use layerfs_content::inode_leaf::InodeKind;
use layerfs_content::ObjectId;
use std::{
    ffi::OsStr,
    fs::{self, Metadata},
    os::unix::ffi::OsStrExt,
    path::Path,
};

/// Refuses a source that is not itself one real directory.
pub(crate) fn check_root(source: &Path) -> Result<Metadata, Failure> {
    let metadata = fs::symlink_metadata(source).map_err(Failure::unreadable(source))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(Failure::refused(SourceRefusal::NotDirectory, source));
    }
    Ok(metadata)
}

/// Refuses a mode or time LayerFS cannot store. A link's mode is not stored.
fn check_attributes(kind: InodeKind, stamp: &Stamp) -> Result<(), SourceRefusal> {
    let mask = match kind {
        InodeKind::Symlink => 0o7777,
        InodeKind::Directory => 0o1777,
        InodeKind::RegularFile => 0o777,
    };
    let mode = stamp.mode & 0o7777;
    if mode & !mask != 0 {
        return Err(SourceRefusal::Mode(mode));
    }
    if !(0..1_000_000_000).contains(&stamp.mtime_nsec) {
        return Err(SourceRefusal::Mtime);
    }
    Ok(())
}

/// Observes one child without following it; a name, kind, mode or time
/// LayerFS cannot store is refused by its path.
fn observe(path: &Path, name: &[u8]) -> Result<(InodeKind, Stamp), Failure> {
    let refused = |reason| Failure::refused(reason, path);
    SourceRefusal::check_name(name).map_err(refused)?;
    let metadata = fs::symlink_metadata(path).map_err(Failure::unreadable(path))?;
    let kind = if metadata.file_type().is_symlink() {
        InodeKind::Symlink
    } else if metadata.is_dir() {
        InodeKind::Directory
    } else if metadata.is_file() {
        InodeKind::RegularFile
    } else {
        return Err(refused(SourceRefusal::Special));
    };
    let stamp = Stamp::of(&metadata);
    check_attributes(kind, &stamp).map_err(refused)?;
    Ok((kind, stamp))
}

/// Saves the target of the link at `position` in `directory` and compares the
/// link with its entry in a git index. The rows hold its mode and time from
/// the first look at it: a link that no longer has them was replaced.
fn save_link(
    rows: &Rows,
    position: u32,
    directory: &Path,
    objects: &mut FilesystemObjects<'_>,
    indexes: &GitIndexes,
) -> Result<ObjectId, Failure> {
    let name = rows.name(position);
    let path = directory.join(OsStr::from_bytes(name));
    let metadata = fs::symlink_metadata(&path).map_err(Failure::unreadable(&path))?;
    let stamp = Stamp::of(&metadata);
    if !metadata.file_type().is_symlink() || !rows.entry(position).still(&stamp) {
        return Err(Failure::refused(SourceRefusal::Changed, path));
    }
    let target = read_link(&path, &metadata)?;
    indexes.link((directory, name), u64::from(position), &target, &stamp)?;
    let target = SymlinkTarget::new(target).map_err(content)?;
    emit_symlink(objects, target).map_err(content)
}

/// Adds every entry of `source` to `rows`; link targets go to `objects`.
pub(crate) fn scan(
    source: &Path,
    root: &Metadata,
    rows: &mut Rows,
    objects: &mut FilesystemObjects<'_>,
    indexes: &mut GitIndexes,
    progress: &mut ImportProgress,
) -> Result<(), Failure> {
    progress.counters.entry();
    let root = Stamp::of(root);
    check_attributes(InodeKind::Directory, &root)
        .map_err(|reason| Failure::refused(reason, source))?;
    rows.root(&root)?;
    // The folders found so far are the queue: each adds its own behind it.
    let mut folder = 0;
    while folder < rows.folders() {
        progress.tick()?;
        let directory = rows.path(folder);
        for child in fs::read_dir(&directory).map_err(Failure::unreadable(&directory))? {
            progress.tick()?;
            let child = child.map_err(Failure::unreadable(&directory))?;
            let name = child.file_name();
            let (kind, stamp) = observe(&child.path(), name.as_bytes())?;
            if name == ".git" {
                let stop = progress.stop().map(|stop| &**stop);
                indexes.open(&directory, kind, stop, progress.deadline());
            }
            rows.child(name.as_bytes(), kind, &stamp)?;
            progress.counters.entry();
        }
        let placed = rows.place(folder)?;
        let work = &mut progress.work;
        work.directory_children = work.directory_children.max(placed.len());
        for position in placed {
            if rows.entry(position).kind == InodeKind::Symlink {
                progress.tick()?;
                let target = save_link(rows, position, &directory, objects, indexes)?;
                rows.set_root(position, target);
            }
        }
        folder += 1;
    }
    rows.join()?;
    let work = &mut progress.work;
    work.entries = rows.len() as usize;
    work.unique_files = rows.unique_files() as usize;
    work.regular_aliases = rows.aliases() as usize;
    Ok(())
}
