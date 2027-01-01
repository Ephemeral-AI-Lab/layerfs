//! Recursive mutations use bounded directory pages and SQLite-backed hardlink maps.
use super::mutation::{failure, read_failure, Mutation, Result};
use crate::filesystem::path;
use crate::lookup as args;
use layerfs_content::{
    filesystem::{limits::MAXIMUM_PATH_BYTES, PathName, SymlinkTarget},
    object::inode_leaf::InodeKind,
};
use layerfs_overlay::{
    IndexedOperationRecordChange, IndexedOperationRecordKey, IndexedOperationRecordScope,
    OperationRecordExpectedValue,
};
use layerfs_vfs::{Operation, OperationRecordApply, OverlayOperationRecords, ViewStat};
/// One listed entry: its name, serial and kind.
type Row = (Vec<u8>, u64, InodeKind);
struct Frame {
    path: String,
    serial: u64,
    after: Option<Vec<u8>>,
    rows: std::vec::IntoIter<Row>,
    done: bool,
}
impl Frame {
    fn new(path: String, serial: u64) -> Self {
        Self {
            path,
            serial,
            after: None,
            rows: Vec::new().into_iter(),
            done: false,
        }
    }
}
fn join(path: &str, name: &[u8]) -> Result<String> {
    Ok(format!(
        "{}/{}",
        path.trim_end_matches('/'),
        std::str::from_utf8(name).map_err(args::failed)?
    ))
}
impl Mutation<'_> {
    /// Fills `frame` with its directory's next listed page, each entry with
    /// its kind from one demand for the page (#818 W5): a walk needs no
    /// child's metadata or length to descend.
    fn next_page(&self, frame: &mut Frame) -> Result<()> {
        let page = (self.view)
            .list(self.op.overlay(), frame.serial, frame.after.as_deref())
            .map_err(read_failure)?;
        let serials: Vec<u64> = page.entries.iter().map(|(_, serial)| *serial).collect();
        let kinds = (self.view)
            .kinds(self.op.overlay(), &serials)
            .map_err(read_failure)?;
        frame.after = page.continuation;
        frame.done = frame.after.is_none();
        let rows = page.entries.into_iter().zip(kinds);
        frame.rows = rows
            .map(|((name, serial), kind)| (name, serial, kind))
            .collect::<Vec<Row>>()
            .into_iter();
        Ok(())
    }
    /// Refuses moving the folder `top` from `from` to `to` if any entry below
    /// it would have a path longer than `MAXIMUM_PATH_BYTES`.
    fn check_moved_paths(&self, top: u64, from: &str, to: &str) -> Result<()> {
        if to.len() <= from.len() {
            return Ok(());
        }
        let mut stack = vec![(to.len(), top, None::<Vec<u8>>)];
        while let Some((dir_len, serial, after)) = stack.pop() {
            let page = (self.view)
                .list(self.op.overlay(), serial, after.as_deref())
                .map_err(read_failure)?;
            for (name, _) in &page.entries {
                let len = dir_len + 1 + name.len();
                if len > MAXIMUM_PATH_BYTES {
                    return Err(path::too_long_below(to, len));
                }
            }
            if let Some(continuation) = page.continuation {
                stack.push((dir_len, serial, Some(continuation)));
            }
            if page.entries.is_empty() || dir_len >= MAXIMUM_PATH_BYTES - 1 {
                continue;
            }
            let serials: Vec<u64> = page.entries.iter().map(|(_, serial)| *serial).collect();
            let kinds = (self.view)
                .kinds(self.op.overlay(), &serials)
                .map_err(read_failure)?;
            for ((name, child_serial), kind) in page.entries.into_iter().zip(kinds) {
                if kind == InodeKind::Directory {
                    stack.push((dir_len + 1 + name.len(), child_serial, None));
                }
            }
        }
        Ok(())
    }
    /// Removes the entry at `path`; a folder that is not empty only when
    /// `recursive`, else it is refused `NotEmpty`.
    pub fn remove(&mut self, path: &str, recursive: bool) -> Result<()> {
        if path == "/" {
            return Err(args::invalid("cannot remove the root"));
        }
        let top = self.resolve(path)?;
        if top.kind != InodeKind::Directory {
            let (parent, name) = self.parent(path)?;
            self.apply(Operation::Unlink { parent, name })?;
            return Ok(());
        }
        if !recursive {
            let page = (self.view)
                .list(self.op.overlay(), top.serial, None)
                .map_err(read_failure)?;
            if !page.entries.is_empty() {
                return Err(args::refuse(
                    "NotEmpty",
                    format!("{path} is a folder that is not empty"),
                    layerfs_protocol::sdk::SdkValue::map([(
                        "path",
                        layerfs_protocol::sdk::SdkValue::text(path),
                    )]),
                ));
            }
        }
        let mut stack = vec![Frame::new(path.to_owned(), top.serial)];
        while let Some(frame) = stack.last_mut() {
            let next = match frame.rows.next() {
                Some(row) => Some(row),
                None if frame.done => None,
                None => {
                    self.next_page(frame)?;
                    continue;
                }
            };
            if let Some((name, serial, kind)) = next {
                let child = join(&frame.path, &name)?;
                if kind == InodeKind::Directory {
                    stack.push(Frame::new(child, serial));
                } else {
                    self.apply(Operation::Unlink {
                        parent: frame.serial,
                        name: PathName::from_bytes(&name).map_err(args::content)?,
                    })?;
                }
            } else {
                let frame = stack.pop().expect("directory");
                let (parent, name) = self.parent(&frame.path)?;
                self.apply(Operation::Rmdir { parent, name })?;
            }
        }
        Ok(())
    }
    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        overlap(from, to, false)?;
        let top = self.resolve(from)?;
        if self.optional(to)?.is_some() {
            return Err(exists(to));
        }
        let (parent, name) = self.parent(from)?;
        let (new_parent, new_name) = if self.create_parents {
            if top.kind == InodeKind::Directory {
                self.check_moved_paths(top.serial, from, to)?;
            }
            self.write_parent(to)?
        } else {
            let dest = self.parent(to)?;
            if top.kind == InodeKind::Directory {
                self.check_moved_paths(top.serial, from, to)?;
            }
            dest
        };
        let destination_path = Some(
            to.rsplit_once('/')
                .expect("path")
                .0
                .split('/')
                .filter(|s| !s.is_empty())
                .map(PathName::new)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(args::content)?,
        );
        self.apply(Operation::Rename {
            parent,
            name,
            new_parent,
            new_name,
            replace: false,
            destination_path,
        })?;
        Ok(())
    }
    /// Copies the entry at `from` to `to`, a folder with everything in it.
    /// An existing `to` is refused `Exists` unless `overwrite`: a file
    /// copied onto a file is refilled in place, anything else is removed
    /// first.
    pub fn copy(&mut self, from: &str, to: &str, index: u64, overwrite: bool) -> Result<()> {
        overlap(from, to, overwrite)?;
        let existing = self.optional(to)?;
        if existing.is_some() && !overwrite {
            return Err(exists(to));
        }
        let top = self.resolve(from)?;
        if let Some(target) = self.displace(to, existing, top.kind)? {
            let (serial, mode) = (top.serial, top.metadata.mode);
            let read = |mutation: &Self, offset| {
                mutation.read(serial, offset, layerfs_overlay::READ_WINDOW as u32)
            };
            return self.refill(&target, mode, top.logical_len, read);
        }
        if self.create_parents {
            self.write_parent(to)?;
        }
        self.linking(index, |mutation, scope| {
            mutation.copy_one(top.serial, to, scope)?;
            if top.kind != InodeKind::Directory {
                return Ok(());
            }
            let mut stack = vec![Frame::new(from.to_owned(), top.serial)];
            while let Some(frame) = stack.last_mut() {
                let next = match frame.rows.next() {
                    Some(row) => Some(row),
                    None if frame.done => {
                        stack.pop();
                        continue;
                    }
                    None => {
                        mutation.next_page(frame)?;
                        continue;
                    }
                };
                let Some((name, serial, kind)) = next else {
                    continue;
                };
                let source = join(&frame.path, &name)?;
                let target = format!("{to}{}", &source[from.len()..]);
                if target.len() > MAXIMUM_PATH_BYTES {
                    return Err(path::too_long_below(to, target.len()));
                }
                if kind == InodeKind::RegularFile {
                    mutation.provide(serial, frame.rows.as_slice())?;
                }
                mutation.copy_one(serial, &target, scope)?;
                if kind == InodeKind::Directory {
                    stack.push(Frame::new(source, serial));
                }
            }
            Ok(())
        })
    }
    /// Brings what the copy of the file `serial` reads, together with that
    /// of the files after it in its page, `rows`, where each demand costs a
    /// round trip (PostgreSQL).
    fn provide(&self, serial: u64, rows: &[Row]) -> Result<()> {
        let store = &self.workspace.store;
        if !store.batched_reads() {
            return Ok(());
        }
        let after = (rows.iter())
            .filter(|(_, _, kind)| *kind == InodeKind::RegularFile)
            .map(|(_, serial, _)| *serial);
        let files = std::iter::once(serial).chain(after);
        let whole = store
            .policy()
            .construction()
            .capacities()
            .whole_file_raw_limit;
        (self.view.base())
            .provide_next(files, whole)
            .map_err(read_failure)
    }
    /// Runs `copy` change `index` with its hardlink map: the operation
    /// records under `scope` that map each source file's serial to its
    /// copy's, so a second name of one file links to the same copy.
    pub(super) fn linking(
        &mut self,
        index: u64,
        copy: impl FnOnce(&mut Self, IndexedOperationRecordScope) -> Result<()>,
    ) -> Result<()> {
        let owner = self
            .op
            .overlay()
            .acquire_operation(self.workspace.route(), index + 1)
            .map_err(args::failed)?;
        let scope = IndexedOperationRecordScope {
            owner,
            file_scope: index,
        };
        let result = copy(self, scope);
        // Unknown operation custody is kept rather than released or replayed.
        if result
            .as_ref()
            .is_err_and(|e: &layerfs_protocol::sdk::SdkRefusal| e.code == "Unknown")
        {
            return result;
        }
        self.op
            .overlay()
            .release_operation(self.workspace.route(), owner)
            .map_err(args::failed)?;
        result
    }
    /// The copy of the source file `serial` the map holds, if any.
    pub(super) fn copied(
        &self,
        scope: IndexedOperationRecordScope,
        serial: u64,
    ) -> Result<Option<u64>> {
        let held = (self.op.overlay())
            .operation_record_get(scope, link_key(serial))
            .map_err(failure)?
            .value;
        match held {
            Some(bytes) => Ok(Some(u64::from_be_bytes(
                bytes.as_slice().try_into().map_err(args::failed)?,
            ))),
            None => Ok(None),
        }
    }
    /// Records `copy` as the copy of the source file `serial`.
    pub(super) fn remember(
        &self,
        scope: IndexedOperationRecordScope,
        serial: u64,
        copy: u64,
    ) -> Result<()> {
        let change = IndexedOperationRecordChange {
            key: link_key(serial),
            expected: OperationRecordExpectedValue::Missing,
            value: Some(copy.to_be_bytes().to_vec()),
        };
        let applied = (self.op.overlay())
            .operation_record_apply(scope, vec![change])
            .map_err(failure)?
            .value;
        match applied {
            OperationRecordApply::Applied => Ok(()),
            _ => Err(args::failed("copy hardlink index collision")),
        }
    }
    fn copy_one(
        &mut self,
        serial: u64,
        to: &str,
        scope: IndexedOperationRecordScope,
    ) -> Result<()> {
        let source = self
            .view
            .stat(self.op.overlay(), serial)
            .map_err(read_failure)?;
        let (parent, name) = self.parent(to)?;
        if source.kind == InodeKind::RegularFile {
            if let Some(serial) = self.copied(scope, serial)? {
                self.apply(Operation::Link {
                    serial,
                    parent,
                    name,
                })?;
                return Ok(());
            }
        }
        let operation = match source.kind {
            InodeKind::Directory => Operation::Mkdir {
                parent,
                name,
                mode: source.metadata.mode,
            },
            InodeKind::RegularFile => Operation::Create {
                parent,
                name,
                mode: source.metadata.mode,
            },
            InodeKind::Symlink => Operation::Symlink {
                parent,
                name,
                target: SymlinkTarget::new(
                    self.view
                        .readlink(self.op.overlay(), serial)
                        .map_err(read_failure)?
                        .as_bytes()
                        .to_vec(),
                )
                .map_err(args::content)?,
            },
        };
        let copied = self
            .apply(operation)?
            .ok_or_else(|| args::failed("copy inode"))?;
        if source.kind == InodeKind::RegularFile {
            let mut offset = 0;
            while offset < source.logical_len {
                let bytes = self.read(serial, offset, layerfs_overlay::READ_WINDOW as u32)?;
                if bytes.is_empty() {
                    return Err(args::failed("copy shortened"));
                }
                self.write_at(copied.serial, offset, &bytes)?;
                offset += bytes.len() as u64;
            }
            self.remember(scope, serial, copied.serial)?;
        }
        Ok(())
    }
}
impl Mutation<'_> {
    /// Makes room at `to`, which held `existing`, for a copy of an entry of
    /// `kind`: a file a file replaces is kept and answered, to be refilled
    /// in place; anything else there is removed with everything under it.
    pub(super) fn displace(
        &mut self,
        to: &str,
        existing: Option<ViewStat>,
        kind: InodeKind,
    ) -> Result<Option<ViewStat>> {
        match existing {
            None => Ok(None),
            Some(file) if file.kind == InodeKind::RegularFile && kind == file.kind => {
                Ok(Some(file))
            }
            Some(_) => self.remove(to, true).map(|()| None),
        }
    }
}
/// The hardlink map's key of the source file `serial`.
fn link_key(serial: u64) -> IndexedOperationRecordKey {
    let mut raw = [0; 32];
    raw[..8].copy_from_slice(&serial.to_be_bytes());
    IndexedOperationRecordKey {
        kind: 0x53444b43,
        key: raw,
    }
}
pub(super) fn exists(to: &str) -> layerfs_protocol::sdk::SdkRefusal {
    let message = format!("{to} already exists");
    args::refuse("Exists", message, layerfs_protocol::sdk::SdkValue::Null)
}
/// Refuses a copy or move whose `to` is `from` or lies within it, or of
/// the root; with `replacing` (a copy that removes what `to` holds) also
/// one whose `from` lies within `to`.
pub(super) fn overlap(from: &str, to: &str, replacing: bool) -> Result<()> {
    let within = |path: &str, folder: &str| path.starts_with(&format!("{folder}/"));
    if from == to || from == "/" || within(to, from) || (replacing && within(from, to)) {
        Err(args::invalid("source and destination overlap"))
    } else {
        Ok(())
    }
}
