//! Synchronous VFS calls for one local drive. All ownership is per open, never per name.
mod links;
mod spelling;
use crate::{Node, Status, INVALID, IO, UNSUPPORTED};
use layerfs_content::{filesystem::PathName, object::inode_leaf::InodeKind};
use layerfs_overlay::{KernelDirectoryRead, KernelMount, PAGE_ROWS, READ_WINDOW, WRITE_WINDOW};
use layerfs_vfs::ports::{
    mount::{Fence, MountServices, RequestServices},
    wait::wait,
};
use layerfs_vfs::requests::{
    create, remove, rename, write, Declined, DirectoryStep, DirectoryStream, KernelData,
    KernelMutation, KernelRead, MutationInput, MutationRequest, ReadDataInput,
};
use layerfs_vfs::{KernelReadOperation as Read, Position, Refusal, ViewStat};
use std::sync::{
    atomic::{AtomicU64, Ordering::Relaxed},
    Arc, Mutex,
};
use std::time::SystemTime;

// Hidden, System, Archive and NotContentIndexed. File type and writable
// mode are always derived from the inode.
const ARCHIVE: u32 = 0x20;
const NOT_INDEXED: u32 = 0x2000;
const STORED_FLAGS: u32 = 0x06 | ARCHIVE | NOT_INDEXED;

type Result<T> = std::result::Result<T, Status>;

// Only a VFS Declined proves that this window did not publish. Preserve
// that distinction until the WinFsp write has decided its byte count.
type MutationResult<T> = std::result::Result<T, MutationError>;
enum MutationError {
    Declined(Declined),
    Failed(Status),
}

impl From<MutationError> for Status {
    fn from(error: MutationError) -> Self {
        match error {
            MutationError::Declined(reason) => declined(reason),
            MutationError::Failed(status) => status,
        }
    }
}

fn refused(why: Refusal) -> Status {
    match why {
        Refusal::Missing => 0xc0000034,
        Refusal::Exists => 0xc0000035,
        Refusal::NotDirectory => 0xc0000103,
        Refusal::IsDirectory => 0xc00000ba,
        Refusal::NotEmpty => 0xc0000101,
        Refusal::NotPermitted => 0xc0000022,
        Refusal::Unsupported => UNSUPPORTED,
        _ => INVALID,
    }
}

fn declined(why: Declined) -> Status {
    match why {
        Declined::Refused(reason) => refused(reason),
        Declined::NoSpace => 0xc000007f,
        Declined::Contended => 0xc0000043,
        Declined::TargetTooLong => INVALID,
    }
}

fn name(bytes: &[u8]) -> Result<PathName> {
    if bytes.contains(&b':') || bytes.contains(&b'/') {
        return Err(INVALID);
    }
    PathName::from_bytes(bytes).map_err(|_| INVALID)
}

impl Node {
    fn new(stat: &ViewStat, handle: u64) -> Result<Self> {
        let time = (i128::from(stat.metadata.mtime_seconds) + 11_644_473_600) * 10_000_000
            + i128::from(stat.metadata.mtime_nanoseconds / 100);
        Ok(Self {
            serial: stat.serial,
            handle,
            size: stat.logical_len,
            time: time.clamp(0, i128::from(u64::MAX)) as u64,
            mode: stat.metadata.mode,
            reparse: u32::from(stat.kind == InodeKind::Symlink),
            aliases: u32::from(stat.namespace_refs > 1),
            attributes: 0,
            directory: (stat.kind == InodeKind::Directory) as u32,
        })
    }
}

pub(crate) struct Kernel {
    pub(crate) closing: std::sync::atomic::AtomicBool,
    services: Arc<dyn MountServices>,
    mount: KernelMount,
    root: u64,
    spellings: Option<Mutex<spelling::Names>>,
    flags: Mutex<std::collections::HashMap<u64, u32>>,
    next: AtomicU64,
    pub fence: Fence,
    pub opens: AtomicU64,
    pub lookups: AtomicU64,
    // Coarse WinFsp guard serializes requests through LeaveOperation.
    // A single Write can span several engine windows.
    replies: Mutex<Vec<KernelMutation>>,
    failure: Mutex<Option<layerfs_vfs::requests::MutationFailure>>,
}

// A successful non-root LOOKUP owes one FORGET. A path walk holds its
// current component until its child has been acquired. Only Open transfers
// the final obligation to the descriptor returned to WinFsp.
struct Lookup<'a> {
    kernel: &'a Kernel,
    node: Node,
    owned: bool,
}

impl Drop for Lookup<'_> {
    fn drop(&mut self) {
        if self.owned {
            self.kernel.forget(self.node.serial)
        }
    }
}

impl Kernel {
    pub fn new(
        services: Arc<dyn MountServices>,
        mount: KernelMount,
        root: u64,
        fold: bool,
    ) -> Self {
        Self {
            closing: Default::default(),
            services,
            mount,
            root,
            spellings: fold.then(Default::default),
            flags: Mutex::default(),
            next: AtomicU64::new(1),
            fence: Fence::default(),
            opens: AtomicU64::new(0),
            lookups: AtomicU64::new(0),
            replies: Mutex::default(),
            failure: Mutex::default(),
        }
    }

    pub fn fail(&self, err: impl std::fmt::Debug) -> Status {
        self.fence.stop();
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "WinFsp mount fenced: {err:?}");
        IO
    }

    fn request(&self) -> Result<(Arc<dyn RequestServices>, u64)> {
        let services = self
            .services
            .request(&self.fence)
            .map_err(|e| self.fail(e))?;
        Ok((services, self.next.fetch_add(1, Relaxed)))
    }

    fn observe(&self, serial: u64, handle: Option<u64>, op: Read) -> Result<(ViewStat, u64)> {
        let (services, id) = self.request()?;
        let answer = KernelRead::prepare(services, self.mount, id, serial, handle, op)
            .map_err(|e| self.fail(e))?;
        let value = answer
            .value()
            .map(|v| {
                (
                    v.stat.clone(),
                    v.file
                        .map(|h| h.owner_id())
                        .or_else(|| v.directory.map(|h| h.owner_id()))
                        .unwrap_or_default(),
                )
            })
            .map_err(refused);
        answer.dispose().map_err(|e| self.fail(e))?;
        value
    }

    fn forget(&self, serial: u64) {
        if serial == self.root {
            return;
        }
        if let Ok((s, _)) = self.request() {
            match wait(s.forget(self.mount, serial, 1, None)) {
                Ok(_) => {
                    self.lookups.fetch_sub(1, Relaxed);
                }
                Err(e) => {
                    self.fail(e);
                }
            }
        }
    }

    fn walk(&self, path: &str) -> Result<Lookup<'_>> {
        let mut current = Lookup {
            kernel: self,
            node: Node {
                serial: self.root,
                directory: 1,
                ..Node::default()
            },
            owned: false,
        };
        if path.is_empty() || path == r"\" {
            current.node = self.stat(current.node)?;
            return Ok(current);
        }
        for element in path.strip_prefix('\\').ok_or(INVALID)?.split('\\') {
            current = self.child(current.node.serial, element)?;
        }
        Ok(current)
    }

    fn child(&self, parent: u64, element: &str) -> Result<Lookup<'_>> {
        let (stat, _) = self.observe(
            parent,
            None,
            Read::Lookup {
                parent,
                name: name(element.as_bytes())?,
            },
        )?;
        self.lookups.fetch_add(1, Relaxed);
        let mut child = Lookup {
            kernel: self,
            node: Node {
                serial: stat.serial,
                ..Node::default()
            },
            owned: true,
        };
        child.node = self.describe(&stat, 0)?;
        Ok(child)
    }

    fn parent(&self, path: &str) -> Result<(Lookup<'_>, PathName)> {
        let (prefix, leaf) = path.rsplit_once('\\').ok_or(INVALID)?;
        Ok((self.walk(prefix)?, name(leaf.as_bytes())?))
    }

    fn remember_flags(&self, serial: u64, bits: u32) {
        let mut cache = self.flags.lock().unwrap();
        if cache.len() >= 512 {
            cache.clear();
        }
        cache.insert(serial, bits);
    }

    // The native operation guard serializes lookup and publication. A handle's
    // initial flags can be stale after SetBasicInfo through another name.
    pub fn flags(&self, node: Node) -> Result<u32> {
        if node.reparse != 0 {
            return Ok(0);
        }
        if let Some(bits) = self.flags.lock().unwrap().get(&node.serial) {
            return Ok(*bits);
        }
        let bits = self
            .services
            .windows_flags(node.serial)
            .map_err(|e| self.fail(e))?;
        self.remember_flags(node.serial, bits);
        Ok(bits)
    }

    pub fn by_name(&self, path: &str) -> Result<Node> {
        let mut node = self.walk(path)?.node;
        node.attributes = self.flags(node)?;
        Ok(node)
    }

    pub fn stat(&self, node: Node) -> Result<Node> {
        let serial = node.serial;
        let (stat, _) = self.observe(
            serial,
            (node.handle != 0).then_some(node.handle),
            Read::Getattr { serial },
        )?;
        let mut desc = self.describe(&stat, node.handle)?;
        desc.attributes = self.flags(desc)?;
        Ok(desc)
    }

    pub fn open(&self, path: &str, writable: bool) -> Result<Node> {
        let mut found = self.walk(path)?;
        let mut node = found.node;
        let attributes = self.flags(node)?;
        if node.directory == 0 && node.reparse == 0 {
            if writable && node.mode & 0o222 == 0 {
                return Err(0xc0000022);
            }
            let serial = node.serial;
            let (stat, handle) = self.observe(serial, None, Read::Open { serial, writable })?;
            node = Node::new(&stat, handle)?;
        }
        node.attributes = attributes;
        found.owned = false;
        self.opens.fetch_add(1, Relaxed);
        Ok(node)
    }

    pub fn close(&self, node: Node) -> Result<()> {
        if node.directory == 0 && node.reparse == 0 {
            let (s, _) = self.request()?;
            wait(s.close_file(self.mount, node.serial, node.handle)).map_err(|e| self.fail(e))?;
        }
        self.forget(node.serial);
        self.opens.fetch_sub(1, Relaxed);
        Ok(())
    }

    fn retain(&self, e: layerfs_vfs::requests::MutationFailure) -> Status {
        let status = self.fail(&e);
        self.failure.lock().unwrap().get_or_insert(e);
        status
    }

    pub fn replied(&self) {
        for answer in self.replies.lock().unwrap().drain(..) {
            if let Err(e) = answer.replied() {
                self.retain(e);
            }
        }
    }

    fn mutate(
        &self,
        protected: u64,
        handle: Option<u64>,
        open: Option<bool>,
        input: MutationInput,
    ) -> MutationResult<Option<Node>> {
        let (services, request) = self.request().map_err(MutationError::Failed)?;
        let now = write::time(SystemTime::now()).ok_or(MutationError::Failed(IO))?;
        if let Some(cache) = &self.spellings {
            use layerfs_vfs::Operation::*;
            match &input {
                MutationInput::Named(
                    Create { parent, .. }
                    | Mkdir { parent, .. }
                    | WindowsCreate { parent, .. }
                    | Link { parent, .. }
                    | Symlink { parent, .. }
                    | Unlink { parent, .. }
                    | Rmdir { parent, .. }
                    | ReplacePlaceholder { parent, .. },
                ) => {
                    cache.lock().unwrap().remove(parent);
                }
                MutationInput::Named(Rename {
                    parent, new_parent, ..
                }) => {
                    let mut names = cache.lock().unwrap();
                    names.remove(parent);
                    names.remove(new_parent);
                }
                _ => {}
            }
        }
        let answer = KernelMutation::perform(
            services,
            MutationRequest {
                mount: self.mount,
                request,
                protected,
                handle,
                input,
                open,
                now,
            },
        )
        .map_err(|e| MutationError::Failed(self.retain(e)))?;
        let result = answer
            .value()
            .map_err(MutationError::Declined)
            .and_then(|value| {
                let h = value
                    .file
                    .map(|f| f.owner_id())
                    .or(handle)
                    .unwrap_or_default();
                value
                    .stat
                    .as_ref()
                    .map(|stat| Node::new(stat, h))
                    .transpose()
                    .map_err(MutationError::Failed)
            });
        self.replies.lock().unwrap().push(answer);
        result
    }

    pub fn create(
        &self,
        path: &str,
        directory: bool,
        writable: bool,
        attributes: u32,
        descriptor: Option<Vec<u8>>,
    ) -> Result<Node> {
        let (parent, leaf) = self.parent(path)?;
        let serial = parent.node.serial;
        // Match NTFS creation. Indexing follows the parent directory until
        // the child receives an explicit SetBasicInfo.
        let mut flags =
            (attributes & (STORED_FLAGS & !NOT_INDEXED)) | (self.flags(parent.node)? & NOT_INDEXED);
        if !directory {
            flags |= ARCHIVE;
        }
        let readonly = attributes & 1 != 0;
        let op = layerfs_vfs::Operation::WindowsCreate {
            parent: serial,
            name: leaf,
            directory,
            mode: if directory {
                0o755
            } else if readonly {
                0o444
            } else {
                0o644
            },
            descriptor,
            flags,
        };
        let mut node = self
            .mutate(
                serial,
                None,
                (!directory).then_some(writable),
                MutationInput::Named(op),
            )?
            .ok_or_else(|| self.fail("create without attributes"))?;
        node.attributes = flags;
        self.remember_flags(node.serial, flags);
        self.lookups.fetch_add(1, Relaxed);
        self.opens.fetch_add(1, Relaxed);
        Ok(node)
    }

    pub fn remove(&self, node: Node, path: &str, apply: bool) -> Result<()> {
        if node.serial == self.root || self.walk(path)?.node.serial != node.serial {
            return Err(0xc0000022);
        }
        if !apply {
            if node.reparse == 0 && node.directory != 0 && !self.list(node, None, |_, _| false)? {
                return Err(0xc0000101);
            }
            if node.directory == 0 && self.stat(node)?.mode & 0o222 == 0 {
                return Err(0xc0000121);
            }
            return Ok(());
        }
        let (parent, leaf) = self.parent(path)?;
        let serial = parent.node.serial;
        let op = if node.reparse == 0 && node.directory != 0 {
            remove::rmdir(serial, leaf)
        } else {
            remove::unlink(serial, leaf)
        };
        self.mutate(serial, None, None, MutationInput::Named(op))?;
        Ok(())
    }

    pub fn acl(&self, node: Node) -> Result<Option<Vec<u8>>> {
        self.services
            .windows_acl(node.serial)
            .map_err(|e| self.fail(e))
    }
    pub fn set_access(&self, node: Node, rights: u32, descriptor: Vec<u8>) -> Result<()> {
        if node.reparse != 0 {
            return Err(UNSUPPORTED);
        }
        let current = self.stat(node)?;
        let mode = match rights {
            2 => Some((current.mode & !0o077) | 0o600),
            1 if current.mode & 0o100 != 0 => Some(0o500),
            0 if current.mode & 0o100 == 0 => Some(0o400),
            // Moving away from a projected private read DACL must not
            // leave its synthetic read-only bit blocking a named writer.
            _ if matches!(current.mode, 0o400 | 0o500) => Some(current.mode | 0o200),
            _ => None,
        };
        let input = MutationInput::Named(layerfs_vfs::Operation::WindowsSet {
            serial: node.serial,
            mode,
            descriptor: Some(descriptor),
            mtime: None,
            flags: None,
        });
        self.mutate(node.serial, None, None, input)?;
        Ok(())
    }

    // Honor the driver's Cleanup signal without changing mode or times.
    // The callback has no status result, so the caller fences on error.
    pub fn archive(&self, node: Node) -> Result<()> {
        let bits = self.flags(node)?;
        if bits & ARCHIVE != 0 {
            return Ok(());
        }
        let flags = bits | ARCHIVE;
        let input = MutationInput::Named(layerfs_vfs::Operation::WindowsSet {
            serial: node.serial,
            mode: None,
            mtime: None,
            descriptor: None,
            flags: Some(flags),
        });
        self.flags.lock().unwrap().remove(&node.serial);
        self.mutate(node.serial, None, None, input)?.ok_or(IO)?;
        self.remember_flags(node.serial, flags);
        Ok(())
    }

    pub fn basic(&self, node: Node, attributes: u32, ticks: u64) -> Result<Node> {
        let current = self.stat(node)?;
        let mode = if attributes == u32::MAX || node.directory != 0 {
            None
        } else if attributes & 1 != 0 {
            Some(current.mode & !0o222)
        } else {
            Some(current.mode | 0o200)
        };
        let mtime = (ticks != 0).then_some(layerfs_vfs::Time {
            seconds: (ticks / 10_000_000) as i64 - 11_644_473_600,
            nanoseconds: ((ticks % 10_000_000) * 100) as u32,
        });
        let flags = (attributes != u32::MAX)
            .then_some(attributes & STORED_FLAGS)
            .filter(|v| *v != current.attributes);
        if mode.is_none_or(|m| m == current.mode) && mtime.is_none() && flags.is_none() {
            return Ok(current);
        }
        let input = MutationInput::Named(layerfs_vfs::Operation::WindowsSet {
            serial: node.serial,
            mode,
            mtime,
            descriptor: None,
            flags,
        });
        if flags.is_some() {
            self.flags.lock().unwrap().remove(&node.serial);
        }
        let mut updated = self.mutate(node.serial, None, None, input)?.ok_or(IO)?;
        updated.handle = node.handle;
        updated.attributes = flags.unwrap_or(current.attributes);
        self.remember_flags(node.serial, updated.attributes);
        Ok(updated)
    }

    pub fn rename(&self, node: Node, old: &str, new: &str, replace: bool) -> Result<()> {
        let (from, a) = self.parent(old)?;
        let (to, b) = self.parent(new)?;
        if self.walk(old)?.node.serial != node.serial {
            return Err(INVALID);
        }
        let op = rename::rename(from.node.serial, a, to.node.serial, b, u32::from(!replace))
            .map_err(declined)?;
        self.mutate(from.node.serial, None, None, MutationInput::Named(op))?;
        Ok(())
    }

    pub fn overwrite(&self, node: Node, attributes: u32, replace: bool) -> Result<Node> {
        // The guard spans the live flag lookup and publication, including aliases.
        let previous = self.flags(node)?;
        let keep = if replace { 0 } else { previous };
        // An overwrite cannot opt into indexing policy. CREATE_ALWAYS
        // retains that bit. FILE_SUPERSEDE drops it, as on NTFS.
        let flags = keep | (attributes & (STORED_FLAGS & !NOT_INDEXED)) | ARCHIVE;
        let mode = if attributes & 1 != 0 {
            Some(self.stat(node)?.mode & !0o222)
        } else if replace {
            let mode = self.stat(node)?.mode;
            (mode & 0o222 == 0).then_some(mode | 0o200)
        } else {
            None
        };
        let changed = (flags != previous).then_some(flags);
        if changed.is_some() {
            self.flags.lock().unwrap().remove(&node.serial);
        }
        let input = MutationInput::WindowsOverwrite {
            mode,
            flags: changed,
        };
        let mut updated = self
            .mutate(node.serial, Some(node.handle), None, input)?
            .ok_or(IO)?;
        updated.attributes = flags;
        if changed.is_some() {
            self.remember_flags(node.serial, flags);
        }
        Ok(updated)
    }

    pub fn resize(&self, node: Node, size: u64, allocation: bool) -> Result<Node> {
        if allocation {
            let current = self.stat(node)?;
            if size >= current.size {
                return Ok(current);
            }
        }
        let change = write::AttributeChange {
            size: Some(size),
            ..Default::default()
        };
        let input = write::set_attributes(
            node.serial,
            true,
            (0, 0),
            change,
            write::time(SystemTime::now()).ok_or(IO)?,
        )
        .map_err(declined)?;
        self.mutate(node.serial, Some(node.handle), None, input)?
            .ok_or(IO)
    }

    pub fn read(
        &self,
        node: Node,
        offset: u64,
        out: &mut [std::mem::MaybeUninit<u8>],
    ) -> Result<u32> {
        let mut done = 0;
        for chunk in out.chunks_mut(READ_WINDOW as usize) {
            let (s, id) = self.request()?;
            let input = ReadDataInput::File {
                offset: offset.checked_add(done as u64).ok_or(INVALID)?,
                length: chunk.len() as u32,
            };
            let data = KernelData::read(s, self.mount, id, node.serial, Some(node.handle), input)
                .map_err(|e| self.fail(e))?
                .map_err(refused)?;
            let n = data.bytes().len();
            for (slot, byte) in chunk[..n].iter_mut().zip(data.bytes().iter()) {
                slot.write(*byte);
            }
            done += n;
            if n < chunk.len() {
                break;
            }
        }
        if done == 0 && !out.is_empty() {
            return Err(0xc0000011);
        }
        Ok(done as u32)
    }

    pub fn write(
        &self,
        mut node: Node,
        offset: u64,
        flags: u32,
        mut data: &[u8],
    ) -> Result<(Node, u32)> {
        let append = flags & 1 != 0;
        if flags & 2 != 0 {
            node = self.stat(node)?;
            if append {
                return Ok((node, 0));
            }
            data = &data[..data.len().min(node.size.saturating_sub(offset) as usize)];
        }
        let mut done = 0u32;
        for chunk in data.chunks(WRITE_WINDOW) {
            match self.write_window(node, offset, append, done, chunk) {
                Ok(updated) => {
                    node = updated;
                    done += chunk.len() as u32;
                }
                // WinFsp uses the count only on success. A lost reply can
                // hide a published window, so never infer its boundary.
                Err(MutationError::Declined(_)) if done != 0 => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok((node, done))
    }

    fn write_window(
        &self,
        node: Node,
        offset: u64,
        append: bool,
        done: u32,
        chunk: &[u8],
    ) -> MutationResult<Node> {
        let at = if append {
            Position::End
        } else {
            Position::At(
                offset
                    .checked_add(done.into())
                    .ok_or(MutationError::Failed(INVALID))?,
            )
        };
        let input = write::write(at, chunk, false).map_err(MutationError::Declined)?;
        self.mutate(node.serial, Some(node.handle), None, input)?
            .ok_or_else(|| MutationError::Failed(self.fail("write reply missing file information")))
    }

    // A WinFsp enumeration resumes by name. Use a fresh descriptor for
    // prepare_after (never rewind that descriptor), and publish only the
    // accepted prefix. Enumeration returns no lookup references.
    pub fn list(
        &self,
        node: Node,
        marker: Option<String>,
        mut append: impl FnMut(Node, &str) -> bool,
    ) -> Result<bool> {
        let serial = node.serial;
        let (_, handle) = self.observe(serial, None, Read::Opendir { serial })?;
        let result = (|| {
            let (s, id) = self.request()?;
            let stream = match marker {
                Some(name) => wait(DirectoryStream::prepare_after(
                    s,
                    self.mount,
                    id,
                    serial,
                    handle,
                    name.into_bytes(),
                    true,
                )),
                None => wait(DirectoryStream::prepare(
                    s,
                    self.mount,
                    id,
                    serial,
                    handle,
                    KernelDirectoryRead {
                        offset: 2,
                        after: None,
                        attributes: true,
                        names: PAGE_ROWS,
                    },
                )),
            }
            .map_err(|e| self.fail(e))?;
            {
                let mut batch = match wait(stream.next()).map_err(|e| self.fail(e))? {
                    DirectoryStep::End(_) => return Ok(true),
                    DirectoryStep::Batch(batch) => batch,
                };
                let n = batch.entries().count();
                wait(batch.refresh_attributes(n)).map_err(|e| self.fail(e))?;
                let mut count = 0;
                for (entry, _) in batch.entries() {
                    let label = std::str::from_utf8(&entry.name).map_err(|_| INVALID)?;
                    let stat = entry.stat.as_ref().ok_or(IO)?;
                    if !append(self.listed(serial, label, stat)?, label) {
                        break;
                    }
                    count += 1;
                }
                let end = batch.at_end(count);
                drop(wait(batch.accept(count)).map_err(|e| self.fail(e))?);
                // Only at_end means EOF. A full VFS page also ends this
                // response, but WinFsp must ask again with the last marker.
                Ok(end)
            }
        })();
        let (s, _) = self.request()?;
        wait(s.close_directory(self.mount, serial, handle)).map_err(|e| self.fail(e))?;
        result
    }
}
