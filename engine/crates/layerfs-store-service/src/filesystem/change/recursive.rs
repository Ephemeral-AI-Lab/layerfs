//! Recursive mutations use bounded directory pages and a private hardlink map.
use super::mutation::{read_failure, Mutation, Result};
use crate::filesystem::path;
use crate::lookup as args;
use layerfs_content::{
    filesystem::{limits::MAXIMUM_PATH_BYTES, PathName, SymlinkTarget},
    object::inode_leaf::InodeKind,
};
use layerfs_vfs::{Operation, ViewStat};
use std::collections::{hash_map::Entry, HashMap};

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
    pub fn copy(&mut self, from: &str, to: &str, overwrite: bool) -> Result<()> {
        overlap(from, to, overwrite)?;
        let existing = self.optional(to)?;
        if existing.is_some() && !overwrite {
            return Err(exists(to));
        }
        let top = self.resolve(from)?;
        let win = layerfs_overlay::READ_WINDOW as u32;
        if let Some(target) = self.displace(to, existing, top.kind)? {
            let (serial, mode) = (top.serial, top.metadata.mode);
            let read = |m: &Self, o| m.read(serial, o, win);
            return self.refill(&target, mode, top.logical_len, read);
        }
        if self.create_parents {
            self.write_parent(to)?;
        }
        let mut links = HashMap::new();
        let mut one = |me: &mut Self, serial: u64, to: &str, track: bool| -> Result<()> {
            let s = me
                .view
                .stat(me.op.overlay(), serial)
                .map_err(read_failure)?;
            let link = (track && s.kind == InodeKind::RegularFile && s.namespace_refs > 1)
                .then_some((&mut links, serial));
            me.copy_entry(
                s.kind,
                to,
                link,
                || Ok(s.metadata.mode),
                |me| {
                    let ov = me.op.overlay();
                    let b = me.view.readlink(ov, serial).map_err(read_failure)?;
                    SymlinkTarget::new(b.as_bytes().to_vec()).map_err(args::content)
                },
                |me, copied| me.copy_stream(copied, s.logical_len, |m, o| m.read(serial, o, win)),
            )
        };
        one(self, top.serial, to, false)?;
        if top.kind != InodeKind::Directory {
            return Ok(());
        }
        let mut stack = vec![Frame::new(from.to_owned(), top.serial)];
        while let Some(frame) = stack.last_mut() {
            let (name, serial, kind) = match frame.rows.next() {
                Some(row) => row,
                None if frame.done => {
                    stack.pop();
                    continue;
                }
                None => {
                    self.next_page(frame)?;
                    continue;
                }
            };
            let source = join(&frame.path, &name)?;
            let target = format!("{to}{}", &source[from.len()..]);
            if target.len() > MAXIMUM_PATH_BYTES {
                return Err(path::too_long_below(to, target.len()));
            }
            if kind == InodeKind::RegularFile {
                self.provide(serial, frame.rows.as_slice())?;
            }
            one(self, serial, &target, true)?;
            if kind == InodeKind::Directory {
                stack.push(Frame::new(source, serial));
            }
        }
        Ok(())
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

    /// Creates the destination entry or links it to its first copy in `links`.
    pub(super) fn copy_entry(
        &mut self,
        kind: InodeKind,
        to: &str,
        link: Option<(&mut HashMap<u64, u64>, u64)>,
        mode: impl FnOnce() -> Result<u32>,
        target: impl FnOnce(&Self) -> Result<SymlinkTarget>,
        stream: impl FnOnce(&mut Self, u64) -> Result<()>,
    ) -> Result<()> {
        let (parent, name) = self.parent(to)?;
        let vacant = match link.map(|(links, key)| links.entry(key)) {
            Some(Entry::Occupied(hit)) => {
                self.apply(Operation::Link {
                    serial: *hit.get(),
                    parent,
                    name,
                })?;
                return Ok(());
            }
            Some(Entry::Vacant(slot)) => Some(slot),
            None => None,
        };
        let op = match kind {
            InodeKind::Directory | InodeKind::RegularFile => {
                let mode = mode()?;
                if kind == InodeKind::Directory {
                    Operation::Mkdir { parent, name, mode }
                } else {
                    Operation::Create { parent, name, mode }
                }
            }
            InodeKind::Symlink => Operation::Symlink {
                parent,
                name,
                target: target(self)?,
            },
        };
        let copied = self.apply(op)?.ok_or_else(|| args::failed("copy inode"))?;
        if kind == InodeKind::RegularFile {
            stream(self, copied.serial)?;
        }
        if let Some(slot) = vacant {
            slot.insert(copied.serial);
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
