//! Deferred kernel enumeration and exact descriptor release.
use super::{
    accounting::Opcode,
    failure::{failed, KernelInput},
    state::Shared,
    terminal, KernelFilesystem,
};
use crate::RequestDisposition;
use fuser::{
    Errno, FileHandle, FileType, INodeNo, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, Request,
};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_overlay::{KernelDirectoryRead, PAGE_ROWS, READ_WINDOW};
use layerfs_vfs::{
    ports::mount::ServiceError,
    requests::{DirectoryStep, DirectoryStream},
};
use std::{
    ffi::OsStr,
    io,
    os::unix::ffi::OsStrExt,
    sync::atomic::{AtomicUsize, Ordering},
};

/// The smallest directory entry: 24 bytes and a name, padded to 8.
const ENTRY_BYTES: usize = 32;
/// The smallest READDIR reply the kernel asks for: one page.
const REPLY_BYTES: usize = 4096;

/// The bytes this mount's last READDIR replies had room for, and the bytes of
/// one of their entries on average. The request carries the first, but the
/// pinned library does not pass it on, so each reply tells it: one that
/// refused a name was full, and one that took a whole window may have room for
/// more. A window lists a few names more than such a reply can hold, and
/// hardly any that only the next reply can send: neighbours in a directory
/// have names of about one length. Both are hints. A window that was too short
/// leaves its reply room and the kernel asks again after its last name.
pub(super) struct DirectoryRoom {
    bytes: AtomicUsize,
    entry: AtomicUsize,
}
impl Default for DirectoryRoom {
    fn default() -> Self {
        Self {
            bytes: AtomicUsize::new(REPLY_BYTES),
            entry: AtomicUsize::new(ENTRY_BYTES),
        }
    }
}
impl DirectoryRoom {
    fn names(&self) -> usize {
        let fit = self.bytes.load(Ordering::Relaxed) / self.entry.load(Ordering::Relaxed);
        (fit + fit / 16 + 1).min(PAGE_ROWS)
    }
    /// A reply refused a name after `entries` of `used` bytes.
    fn full(&self, used: usize, entries: usize) {
        let room = used.next_multiple_of(REPLY_BYTES).max(REPLY_BYTES);
        self.bytes.store(room, Ordering::Relaxed);
        self.lengths(used, entries);
    }
    /// A reply took every name of its window, `entries` of `used` bytes in
    /// all, and more follow: their names are shorter than the last ones, or
    /// the reply has more room than any before.
    fn taken(&self, used: usize, entries: usize) {
        if used >= self.bytes.load(Ordering::Relaxed) {
            let room = (2 * used).min(READ_WINDOW);
            self.bytes.store(room, Ordering::Relaxed);
        }
        self.lengths(used, entries);
    }
    fn lengths(&self, used: usize, entries: usize) {
        let entry = used.checked_div(entries).unwrap_or(0).max(ENTRY_BYTES);
        self.entry.store(entry, Ordering::Relaxed);
    }
}

pub(super) enum DirectoryReply {
    Names(ReplyDirectory),
    Plus(ReplyDirectoryPlus),
}
impl DirectoryReply {
    fn ok(self) {
        match self {
            Self::Names(reply) => reply.ok(),
            Self::Plus(reply) => reply.ok(),
        }
    }

    fn error(self, error: Errno) {
        match self {
            Self::Names(reply) => reply.error(error),
            Self::Plus(reply) => reply.error(error),
        }
    }
}

impl KernelFilesystem {
    pub(super) fn read_directory(
        &self,
        req: &Request,
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        reply: DirectoryReply,
    ) {
        let opcode = match &reply {
            DirectoryReply::Names(_) => Opcode::Readdir,
            DirectoryReply::Plus(_) => Opcode::Readdirplus,
        };
        let Some((permit, reply)) = self.receive_reply(opcode, 0, reply, DirectoryReply::error)
        else {
            return;
        };
        let shared = self.shared.clone();
        let request = req.unique().0;
        let walking = offset == 0
            && matches!(reply, DirectoryReply::Plus(_))
            && shared.traversal.walking(req.pid(), inode);
        let (attributes, names) = match &reply {
            DirectoryReply::Names(_) => (false, shared.room.names()),
            DirectoryReply::Plus(reply) => (
                shared.traversal.list(req.pid(), handle, offset),
                super::plus::window(reply),
            ),
        };
        self.serve(
            permit,
            Box::pin(async move {
                let mount = shared.mount;
                let input = KernelInput::Directory {
                    inode: inode.0,
                    handle: handle.0,
                    offset,
                };
                let prepared = async {
                    let serial = shared
                        .identity
                        .serial(inode)
                        .map_err(|error| io::Error::from_raw_os_error(error.code()))?;
                    let services = shared.request()?;
                    let read = KernelDirectoryRead {
                        offset,
                        after: None,
                        attributes,
                        names,
                    };
                    Ok::<_, ServiceError>(
                        DirectoryStream::prepare(services, mount, request, serial, handle.0, read)
                            .await,
                    )
                }
                .await;
                match prepared {
                    Ok(Ok(stream)) => match reply {
                        DirectoryReply::Plus(reply) if attributes || walking => {
                            super::plus::enumerate(reply, stream, &shared).await
                        }
                        names => enumerate(names, stream, &shared).await,
                    },
                    // An offset from before the handle's last rewind: the
                    // visit recorded nothing and nothing is retained.
                    Ok(Err(failure)) if failure.rewound() => {
                        reply.error(Errno::EINVAL);
                        RequestDisposition::Complete
                    }
                    // The open directory's serial was dropped by an install:
                    // this request alone answers ESTALE.
                    Ok(Err(failure)) if failure.stale() => {
                        reply.error(Errno::ESTALE);
                        terminal::directory(&shared.fence, failure).await
                    }
                    // The typed failure still owns whatever was acquired.
                    Ok(Err(failure)) if failure.fenced() => {
                        reply.error(terminal::STOPPED);
                        terminal::directory(&shared.fence, failure).await
                    }
                    Ok(Err(failure)) => {
                        reply.error(Errno::EIO);
                        failed(request, mount, input, Box::new(failure))
                    }
                    Err(error) => {
                        reply.error(Errno::EIO);
                        failed(request, mount, input, error)
                    }
                }
            }),
        );
    }
    pub(super) fn release_directory(
        &self,
        req: &Request,
        inode: INodeNo,
        handle: FileHandle,
        reply: ReplyEmpty,
    ) {
        let Some((permit, reply)) =
            self.receive_reply(Opcode::Releasedir, 0, reply, ReplyEmpty::error)
        else {
            return;
        };
        let shared = self.shared.clone();
        let serial = self.shared.identity.serial(inode);
        let request = req.unique().0;
        self.serve(
            permit,
            Box::pin(async move {
                let mount = shared.mount;
                let outcome = async {
                    let serial =
                        serial.map_err(|error| io::Error::from_raw_os_error(error.code()))?;
                    let services = shared.request()?;
                    // One owner job finds the open descriptor and closes it.
                    // It only gives back, so a stopped mount never refuses it.
                    let started = std::time::Instant::now();
                    let closed = services.close_directory(mount, serial, handle.0).await;
                    crate::request::charge(crate::request::Phase::CloseDirectory, started);
                    drop(closed?);
                    Ok::<_, ServiceError>(())
                }
                .await;
                match outcome {
                    Ok(()) => {
                        reply.ok();
                        RequestDisposition::Complete
                    }
                    Err(error) => {
                        reply.error(Errno::EIO);
                        failed(
                            request,
                            mount,
                            KernelInput::Release {
                                inode: inode.0,
                                handle: handle.0,
                                directory: true,
                            },
                            error,
                        )
                    }
                }
            }),
        );
    }
}
async fn enumerate(
    mut reply: DirectoryReply,
    mut stream: DirectoryStream,
    shared: &Shared,
) -> RequestDisposition {
    let Shared {
        identity,
        fence,
        room,
        ..
    } = shared;
    let mut reply_bytes = 0;
    let mut sent = 0;
    for (name, serial, cookie) in stream.dots() {
        let inode = match identity.inode(serial) {
            Ok(inode) => inode,
            Err(error) => {
                reply.error(error);
                return RequestDisposition::Retained(Box::new(
                    stream.retain(Box::new(io::Error::from_raw_os_error(error.code()))),
                ));
            }
        };
        if add(
            &mut reply,
            &mut reply_bytes,
            inode,
            cookie,
            FileType::Directory,
            OsStr::new(name),
        ) {
            reply.ok();
            return RequestDisposition::Complete;
        }
        sent += 1;
    }
    loop {
        let batch = match stream.next().await {
            // Nothing is held in the engine after the visits: the reply
            // ends the request.
            Ok(DirectoryStep::End(_)) => {
                reply.ok();
                return RequestDisposition::Complete;
            }
            Ok(DirectoryStep::Batch(batch)) => batch,
            Err(error) => {
                reply.error(terminal::errno(error.fenced(), error.stale()));
                return terminal::directory(fence, error).await;
            }
        };
        let mut accepted = 0;
        let mut refused = false;
        let mut conversion_error = None;
        for (entry, cookie) in batch.entries() {
            let inode = match identity.inode(entry.serial) {
                Ok(inode) => inode,
                Err(error) => {
                    conversion_error = Some(error);
                    break;
                }
            };
            let kind = file_type(entry.kind);
            if add(
                &mut reply,
                &mut reply_bytes,
                inode,
                cookie,
                kind,
                OsStr::from_bytes(&entry.name),
            ) {
                refused = true;
                break;
            }
            accepted += 1;
        }
        if let Some(error) = conversion_error {
            reply.error(error);
            return RequestDisposition::Retained(Box::new(
                batch.retain(Box::new(io::Error::from_raw_os_error(error.code()))),
            ));
        }
        sent += accepted;
        // Linux can request PLUS for the first page of a names-only walk.
        // Its larger records must not train the plain READDIR estimate.
        if matches!(reply, DirectoryReply::Names(_)) {
            if refused {
                room.full(reply_bytes, sent);
            } else if !batch.at_end(accepted) {
                room.taken(reply_bytes, sent);
            }
        }
        stream = match batch.accept(accepted).await {
            Ok(stream) => stream,
            // A fenced publication published nothing: the offered entries
            // are never sent. Any other failure here is retained.
            Err(error) => {
                reply.error(terminal::errno(error.fenced(), error.stale()));
                return terminal::directory(fence, error).await;
            }
        };
    }
}
fn add(
    reply: &mut DirectoryReply,
    used: &mut usize,
    inode: INodeNo,
    cookie: u64,
    kind: FileType,
    name: &OsStr,
) -> bool {
    let size = match reply {
        DirectoryReply::Names(_) => (24 + name.as_bytes().len()).next_multiple_of(8),
        DirectoryReply::Plus(_) => ReplyDirectoryPlus::entry_size(name),
    };
    if size > READ_WINDOW - *used {
        return true;
    }
    // Build a names-only reply directly, without staging attributes or
    // taking lookup references. Both forms publish just the accepted names.
    let full = match reply {
        DirectoryReply::Names(buf) => buf.add(inode, cookie, kind, name),
        DirectoryReply::Plus(buf) => buf.add_entry_only(inode, cookie, kind, name),
    };
    if full {
        return true;
    }
    *used += size;
    false
}

pub(super) fn file_type(kind: InodeKind) -> FileType {
    match kind {
        InodeKind::Directory => FileType::Directory,
        InodeKind::RegularFile => FileType::RegularFile,
        InodeKind::Symlink => FileType::Symlink,
    }
}
