//! Pinned fuser consumes replies once; send/delivery outcomes are unavailable.
use super::{state::Shared, terminal};
use crate::{
    attributes::{refusal, PAGE_BUFFER_BYTES},
    RequestDisposition,
};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, FopenFlags, Generation, INodeNo, ReplyAttr, ReplyData,
    ReplyEntry, ReplyOpen,
};
use layerfs_vfs::{
    ports::mount::RequestServices,
    requests::{KernelData, KernelRead, ReadDataInput},
};
use layerfs_vfs::{KernelReadOperation, Refusal};
use std::{
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};
/// How long the kernel may keep the attributes of an inode, and that a name
/// does not exist. It bounds how long the kernel may answer without asking; it
/// is never what makes an answer correct.
pub(super) const TTL: Duration = Duration::from_secs(60);
/// On mounts without OPEN, keep a positive name for a year so that
/// none is looked up again because of its age. Such a LOOKUP is sent without
/// the folder's lock, and no notification waits for its answer: one from
/// before a merge, taken in late, would make a name good again whose file the
/// merge removes.
const NAME_TTL: Duration = Duration::from_secs(365 * 24 * 60 * 60);
/// How long the kernel may keep a name a LOOKUP answers and the attributes of
/// an inode. Nothing refuses an open of a file that is gone, so until a merge
/// is installed the kernel asks for each name of a file it removes at every
/// open. A folder it removes keeps its name, which programs may be in, and the
/// kernel asks for its attributes at every step into it.
pub(super) const fn name_ttl(writeback: bool, outgoing: bool, kind: FileType) -> Duration {
    if writeback {
        return TTL;
    }
    match (outgoing, kind) {
        (false, _) | (true, FileType::Directory) => NAME_TTL,
        (true, _) => Duration::ZERO,
    }
}
pub(super) const fn attributes_ttl(outgoing: bool, kind: FileType) -> Duration {
    match (outgoing, kind) {
        (true, FileType::Directory) => Duration::ZERO,
        _ => TTL,
    }
}

pub(super) enum ReadReply {
    Entry(ReplyEntry),
    Attr(ReplyAttr),
    Open(ReplyOpen, bool),
    Data(ReplyData, u64, u32),
    Link(ReplyData),
}
impl ReadReply {
    pub fn data_input(&self) -> Option<ReadDataInput> {
        match self {
            Self::Data(_, offset, length) => Some(ReadDataInput::File {
                offset: *offset,
                length: *length,
            }),
            Self::Link(_) => Some(ReadDataInput::Link),
            _ => None,
        }
    }
    pub fn error(self, error: Errno) {
        match self {
            Self::Entry(reply) => reply.error(error),
            Self::Attr(reply) => reply.error(error),
            Self::Open(reply, _) => reply.error(error),
            Self::Data(reply, ..) | Self::Link(reply) => reply.error(error),
        }
    }
    pub fn serve(
        self,
        services: Arc<dyn RequestServices>,
        shared: &Shared,
        request: u64,
        protected: u64,
        handle: Option<u64>,
        operation: KernelReadOperation,
    ) -> RequestDisposition {
        let (reply, input) = match self {
            Self::Data(reply, offset, length) => (reply, ReadDataInput::File { offset, length }),
            Self::Link(reply) => (reply, ReadDataInput::Link),
            reply => {
                return reply.attributes(services, shared, request, protected, handle, operation)
            }
        };
        // Nothing is held in the engine after the visit: the reply ends it.
        match KernelData::read(services, shared.mount, request, protected, handle, input) {
            Ok(Ok(data)) => {
                reply.data(data.bytes());
                RequestDisposition::Complete
            }
            Ok(Err(reason)) => {
                reply.error(refusal(reason));
                RequestDisposition::Complete
            }
            Err(error) => {
                reply.error(terminal::errno(error.fenced(), error.stale()));
                terminal::read(&shared.fence, error)
            }
        }
    }
    /// LOOKUP, GETATTR, OPEN and OPENDIR: one decided inode and its reply.
    fn attributes(
        self,
        services: Arc<dyn RequestServices>,
        shared: &Shared,
        request: u64,
        protected: u64,
        handle: Option<u64>,
        operation: KernelReadOperation,
    ) -> RequestDisposition {
        let mount = shared.mount;
        let answer =
            match KernelRead::prepare(services, mount, request, protected, handle, operation) {
                Ok(answer) => answer,
                Err(error) => {
                    self.error(terminal::errno(error.fenced(), error.stale()));
                    return terminal::read(&shared.fence, error);
                }
            };
        let value = match answer.value() {
            Ok(value) => value,
            Err(reason) => {
                match self {
                    // A missing name is a negative entry the kernel keeps for
                    // TTL. It takes no lookup reference. Every create, link,
                    // mkdir, symlink and rename through the mount replaces it
                    // in the kernel, and a merged install invalidates every
                    // added name (`control/invalidate.rs`).
                    Self::Entry(reply) if reason == Refusal::Missing => {
                        shared.accounting.lookup_missing();
                        reply.entry_with_ttls(&Duration::ZERO, &TTL, &missing(), Generation(0));
                    }
                    reply => reply.error(refusal(reason)),
                }
                return dispose(answer);
            }
        };
        match self {
            Self::Open(reply, directory) => {
                let handle = if directory {
                    value.directory.map(|value| value.owner_id())
                } else {
                    value.file.map(|value| value.owner_id())
                };
                let Some(handle) = handle else {
                    reply.error(Errno::EIO);
                    return RequestDisposition::Retained(Box::new(answer.retain(Box::new(
                        std::io::Error::other("successful kernel open has no handle"),
                    ))));
                };
                let flags = if value.directory.is_some_and(|dir| dir.caches_listing()) {
                    open_flags() | FopenFlags::FOPEN_CACHE_DIR
                } else if directory && !shared.writeback {
                    // An overlapping reader bypasses the inode cache, so it
                    // would skip the kernel's change check at offset zero.
                    // Drop the old pages for a reader resuming by position.
                    FopenFlags::empty()
                } else {
                    open_flags()
                };
                reply.opened(FileHandle(handle), flags);
            }
            reply => {
                let attributes = match shared.identity.attributes(&value.stat) {
                    Ok(attributes) => attributes,
                    Err(error) => {
                        reply.error(error);
                        return RequestDisposition::Retained(Box::new(
                            answer
                                .retain(Box::new(std::io::Error::from_raw_os_error(error.code()))),
                        ));
                    }
                };
                match reply {
                    Self::Entry(reply) => reply.entry_with_ttls(
                        &attributes_ttl(value.outgoing, attributes.kind),
                        &name_ttl(shared.writeback, value.outgoing, attributes.kind),
                        &attributes,
                        Generation(mount.owner_id()),
                    ),
                    Self::Attr(reply) => reply.attr(
                        &attributes_ttl(value.outgoing, attributes.kind),
                        &attributes,
                    ),
                    _ => unreachable!("data is served before, opens above"),
                }
            }
        }
        dispose(answer)
    }
}
/// The entry of a name that does not exist: node id 0, which the kernel
/// treats as ENOENT with a valid entry lifetime. No attribute is read.
fn missing() -> FileAttr {
    FileAttr {
        ino: INodeNo(0),
        size: 0,
        blocks: 0,
        atime: UNIX_EPOCH,
        mtime: UNIX_EPOCH,
        ctime: UNIX_EPOCH,
        crtime: UNIX_EPOCH,
        kind: FileType::RegularFile,
        perm: 0,
        nlink: 0,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: PAGE_BUFFER_BYTES,
        flags: 0,
    }
}
fn dispose(answer: KernelRead) -> RequestDisposition {
    match answer.dispose() {
        Ok(()) => RequestDisposition::Complete,
        Err(error) => RequestDisposition::Retained(Box::new(error)),
    }
}
/// The declared page-cache treatment of every opened or created file, the
/// same for read-only, writable and created descriptors. Pages cached by an
/// earlier open stay valid: every change to a mounted view arrives as a
/// request on this connection, which updates or drops the affected pages
/// itself, and a known base install changes no name, byte, link, attribute or
/// serial of the mounted view. Reads and writes go through the page cache,
/// never around it (no `FOPEN_DIRECT_IO`).
pub(super) fn open_flags() -> FopenFlags {
    FopenFlags::FOPEN_KEEP_CACHE
}
