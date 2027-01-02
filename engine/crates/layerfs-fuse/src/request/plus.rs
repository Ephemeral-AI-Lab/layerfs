//! Linux AUTO requests PLUS at offset zero, even for a names-only walk.
//! Distinct file reads predict demand for file facts. A directory walk
//! alone can use inline child directory metadata already read for kinds.
//! This hint determines work, never which facts are safe to publish.
use super::{
    directory::file_type,
    reply::{attributes_ttl, name_ttl},
    state::Shared,
    terminal,
};
use crate::RequestDisposition;
use fuser::{Errno, FileAttr, FileHandle, FileType, Generation, INodeNo, ReplyDirectoryPlus};
use layerfs_overlay::{PAGE_ROWS, READ_WINDOW};
use layerfs_vfs::{
    requests::{DirectoryBatch, DirectoryStep, DirectoryStream},
    NameBytes,
};
use std::{
    ffi::OsStr,
    io,
    os::unix::ffi::OsStrExt,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

/// A slot holds a PID and the low bits of the first inode read, a request
/// for attributes, or the handle of the listing that consumed that request.
/// The directory hint pairs a PID with the low bits of its last directory.
/// Collisions, concurrent updates and torn observations of the timestamp
/// can only change a prediction. No lock, spin or retry on the read path.
#[derive(Default)]
struct Hint {
    caller: AtomicU64,
    millis: AtomicU64,
    directory: AtomicU64,
}
pub(super) struct Traversal {
    start: Instant,
    callers: [Hint; 16],
}
impl Default for Traversal {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            callers: Default::default(),
        }
    }
}
const FIRST: u32 = 1 << 30;
const DEMAND: u32 = 2 << 30;
const SCANNING: u32 = 3 << 30;
const FINGERPRINT: u32 = FIRST - 1;

impl Traversal {
    fn update(&self, pid: u32, change: impl FnOnce(u32) -> u32) -> u32 {
        let hint = &self.callers[pid as usize % self.callers.len()];
        let now = self.start.elapsed().as_millis() as u64;
        let previous = hint.caller.load(Relaxed);
        let recent = now.saturating_sub(hint.millis.load(Relaxed)) < 1000;
        let state = if recent && (previous >> 32) as u32 == pid {
            previous as u32
        } else {
            0
        };
        let next = change(state);
        hint.caller
            .store((u64::from(pid) << 32) | u64::from(next), Relaxed);
        hint.millis.store(now, Relaxed);
        next
    }
    pub(super) fn read(&self, pid: u32, inode: INodeNo) {
        let first = FIRST | (inode.0 as u32 & FINGERPRINT);
        self.update(pid, |state| {
            if state == DEMAND || (state & !FINGERPRINT == FIRST && state != first) {
                DEMAND
            } else {
                first
            }
        });
    }
    /// Successive listings of different directories by the same caller
    /// predict child lookups. This never requests regular file attributes.
    pub(super) fn walking(&self, pid: u32, inode: INodeNo) -> bool {
        let hint = &self.callers[pid as usize % self.callers.len()];
        let now = self.start.elapsed().as_millis() as u64;
        let key = (u64::from(pid) << 32) | u64::from(inode.0 as u32);
        let previous = hint.directory.load(Relaxed);
        hint.directory.store(key, Relaxed);
        previous != 0
            && previous != key
            && previous >> 32 == u64::from(pid)
            && now.saturating_sub(hint.millis.load(Relaxed)) < 1000
    }

    pub(super) fn list(&self, pid: u32, handle: FileHandle, offset: u64) -> bool {
        let scanning = SCANNING | (handle.0 as u32 & FINGERPRINT);
        self.update(pid, |state| {
            if state == DEMAND || (offset != 0 && state == scanning) {
                scanning
            } else {
                0
            }
        }) == scanning
    }
}

/// Even a large reply may demand at most one window of attributes. Do not
/// train plain READDIR's room estimate with the much larger PLUS records.
pub(super) fn window(reply: &ReplyDirectoryPlus) -> usize {
    let bytes = reply.remaining_capacity().min(READ_WINDOW);
    (bytes / ReplyDirectoryPlus::entry_size("x")).clamp(1, PAGE_ROWS)
}

struct Entry {
    inode: INodeNo,
    cookie: u64,
    kind: FileType,
    name: NameBytes,
    attr: Option<FileAttr>,
}

/// Convert before publication. No projection can fail after a reference
/// becomes visible to the install's invalidation walk.
fn project(batch: &DirectoryBatch, accepted: usize, shared: &Shared) -> Result<Vec<Entry>, Errno> {
    let identity = shared.identity;
    batch
        .entries()
        .take(accepted)
        .map(|(entry, cookie)| {
            Ok(Entry {
                inode: identity.inode(entry.serial)?,
                cookie,
                kind: file_type(entry.kind),
                name: entry.name.clone(),
                attr: entry
                    .speculative_stat()
                    .map(|stat| identity.attributes(stat))
                    .transpose()?,
            })
        })
        .collect()
}

pub(super) async fn enumerate(
    mut reply: ReplyDirectoryPlus,
    stream: DirectoryStream,
    shared: &Shared,
) -> RequestDisposition {
    let mut remaining = reply.remaining_capacity().min(READ_WINDOW);
    for (name, serial, cookie) in stream.dots() {
        let inode = match shared.identity.inode(serial) {
            Ok(inode) => inode,
            Err(error) => {
                reply.error(error);
                return RequestDisposition::Retained(Box::new(
                    stream.retain(Box::new(io::Error::from_raw_os_error(error.code()))),
                ));
            }
        };
        if reply.add_entry_only(inode, cookie, FileType::Directory, name) {
            reply.ok();
            return RequestDisposition::Complete;
        }
        remaining -= ReplyDirectoryPlus::entry_size(name);
    }
    let mut batch = match stream.next().await {
        Ok(DirectoryStep::End(_)) => {
            reply.ok();
            return RequestDisposition::Complete;
        }
        Ok(DirectoryStep::Batch(batch)) => batch,
        Err(error) => {
            reply.error(terminal::errno(error.fenced(), error.stale()));
            return terminal::directory(&shared.fence, error).await;
        }
    };
    // Both forms have exactly the same wire length. Only the names in this
    // prefix can take a lookup, and only when their cookies are fresh.
    let accepted = batch
        .entries()
        .take_while(|(entry, _)| {
            let size = ReplyDirectoryPlus::entry_size(OsStr::from_bytes(&entry.name));
            if size > remaining {
                return false;
            }
            remaining -= size;
            true
        })
        .count();
    if batch.publishes() && batch.needs_attributes() {
        if let Err(error) = batch.refresh_attributes(accepted).await {
            let error = batch.retain(error);
            reply.error(terminal::errno(error.fenced(), error.stale()));
            return terminal::directory(&shared.fence, error).await;
        }
    }
    let entries = match project(&batch, accepted, shared) {
        Ok(entries) => entries,
        Err(error) => {
            reply.error(error);
            return RequestDisposition::Retained(Box::new(
                batch.retain(Box::new(io::Error::from_raw_os_error(error.code()))),
            ));
        }
    };
    let (stream, granted) = match batch.accept_plus(accepted).await {
        Ok(answer) => answer,
        Err(error) => {
            reply.error(terminal::errno(error.fenced(), error.stale()));
            return terminal::directory(&shared.fence, error).await;
        }
    };
    for entry in entries {
        let name = OsStr::from_bytes(&entry.name);
        let full = match entry.attr.filter(|_| granted) {
            Some(attr) => reply.add_with_ttls(
                entry.cookie,
                name,
                &name_ttl(false, false, attr.kind),
                &attributes_ttl(false, attr.kind),
                &attr,
                Generation(shared.mount.owner_id()),
            ),
            None => reply.add_entry_only(entry.inode, entry.cookie, entry.kind, name),
        };
        if full {
            // A mismatch would strand published references. Stop serving
            // this connection, as for an uncertain publication outcome.
            reply.error(Errno::EIO);
            return RequestDisposition::Retained(Box::new(
                stream.retain(Box::new(io::Error::other("READDIRPLUS size mismatch"))),
            ));
        }
    }
    reply.ok();
    RequestDisposition::Complete
}
