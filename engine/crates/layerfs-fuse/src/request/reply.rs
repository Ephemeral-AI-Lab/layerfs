//! Pinned fuser consumes replies once; send/delivery outcomes are unavailable.
use super::{accounting::Accounting, state::ReplySlot, terminal};
use crate::{
    attributes::{refusal, Identity},
    RequestDisposition,
};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, FopenFlags, Generation, INodeNo, ReplyAttr, ReplyData,
    ReplyEntry, ReplyOpen,
};
use layerfs_overlay::KernelMount;
use layerfs_vfs::{
    ports::mount::{Fence, RequestServices},
    requests::{KernelData, KernelRead, ReadDataInput},
};
use layerfs_vfs::{KernelReadOperation, Refusal};
use std::{
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};
/// Entry and attribute lifetime of every reply. It bounds how long the kernel
/// may answer without asking; it is never what makes an answer correct.
pub(super) const TTL: Duration = Duration::from_secs(60);

pub(super) enum ReadReply {
    Entry(ReplyEntry),
    Attr(ReplyAttr),
    Open(ReplyOpen, bool),
    Data(ReplyData),
    Link(ReplyData),
}
impl ReadReply {
    pub fn error(self, error: Errno) {
        match self {
            Self::Entry(reply) => reply.error(error),
            Self::Attr(reply) => reply.error(error),
            Self::Open(reply, _) => reply.error(error),
            Self::Data(reply) | Self::Link(reply) => reply.error(error),
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn serve(
        slot: ReplySlot<Self>,
        services: Arc<dyn RequestServices>,
        fence: Fence,
        mount: KernelMount,
        request: u64,
        protected: u64,
        handle: Option<u64>,
        operation: KernelReadOperation,
        data: Option<ReadDataInput>,
        identity: Identity,
        accounting: Arc<Accounting>,
    ) -> RequestDisposition {
        let Some(input) = data else {
            return Self::attributes(
                slot, services, fence, mount, request, protected, handle, operation, identity,
                accounting,
            )
            .await;
        };
        // Nothing is held in the engine after the visit: the reply ends it.
        match KernelData::read(services, mount, request, protected, handle, input).await {
            Ok(Ok(data)) => {
                if let Some(Self::Data(reply) | Self::Link(reply)) = slot.take() {
                    reply.data(data.bytes());
                }
                RequestDisposition::Complete
            }
            Ok(Err(reason)) => {
                if let Some(reply) = slot.take() {
                    reply.error(refusal(reason));
                }
                RequestDisposition::Complete
            }
            Err(error) => {
                if let Some(reply) = slot.take() {
                    reply.error(terminal::errno(error.fenced(), error.stale()));
                }
                terminal::read(&fence, error).await
            }
        }
    }
    /// LOOKUP, GETATTR, OPEN and OPENDIR: one decided inode and its reply.
    #[allow(clippy::too_many_arguments)]
    async fn attributes(
        slot: ReplySlot<Self>,
        services: Arc<dyn RequestServices>,
        fence: Fence,
        mount: KernelMount,
        request: u64,
        protected: u64,
        handle: Option<u64>,
        operation: KernelReadOperation,
        identity: Identity,
        accounting: Arc<Accounting>,
    ) -> RequestDisposition {
        let answer =
            match KernelRead::prepare(services, mount, request, protected, handle, operation).await
            {
                Ok(answer) => answer,
                Err(error) => {
                    if let Some(reply) = slot.take() {
                        reply.error(terminal::errno(error.fenced(), error.stale()));
                    }
                    return terminal::read(&fence, error).await;
                }
            };
        let value = match answer.value() {
            Ok(value) => value,
            Err(reason) => {
                if let Some(reply) = slot.take() {
                    match reply {
                        // A missing name is a negative entry the kernel keeps for
                        // TTL. It takes no lookup reference. Every create, link,
                        // mkdir, symlink and rename through the mount replaces it
                        // in the kernel, and a merged install invalidates every
                        // added name (`control/invalidate.rs`).
                        Self::Entry(reply) if reason == Refusal::Missing => {
                            accounting.lookup_missing();
                            reply.entry_with_ttls(&Duration::ZERO, &TTL, &missing(), Generation(0));
                        }
                        reply => reply.error(refusal(reason)),
                    }
                }
                return dispose(answer).await;
            }
        };
        if let Some(reply) = slot.take() {
            match reply {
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
                    reply.opened(FileHandle(handle), open_flags());
                }
                reply => {
                    let attributes = match identity.attributes(&value.stat) {
                        Ok(attributes) => attributes,
                        Err(error) => {
                            reply.error(error);
                            return RequestDisposition::Retained(Box::new(answer.retain(
                                Box::new(std::io::Error::from_raw_os_error(error.code())),
                            )));
                        }
                    };
                    match reply {
                        Self::Entry(reply) => {
                            reply.entry(&TTL, &attributes, Generation(mount.owner_id()))
                        }
                        Self::Attr(reply) => reply.attr(&TTL, &attributes),
                        _ => unreachable!("data is served before, opens above"),
                    }
                }
            }
        }
        dispose(answer).await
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
        blksize: 4096,
        flags: 0,
    }
}
async fn dispose(answer: KernelRead) -> RequestDisposition {
    match answer.dispose().await {
        Ok(()) => RequestDisposition::Complete,
        Err(error) => RequestDisposition::Retained(Box::new(error)),
    }
}
/// The declared page-cache treatment of every opened or created file.
pub(super) fn open_flags() -> FopenFlags {
    let cache = crate::request::coherence::open_cache();
    let mut flags = FopenFlags::empty();
    flags.set(FopenFlags::FOPEN_KEEP_CACHE, cache.keep);
    flags.set(FopenFlags::FOPEN_DIRECT_IO, cache.direct);
    flags
}
