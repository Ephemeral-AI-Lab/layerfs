//! Deferred kernel enumeration and exact descriptor release.
use super::{
    accounting::Opcode,
    failure::{failed, KernelInput},
    reply::TTL,
    terminal, KernelFilesystem,
};
use crate::{attributes::Identity, RequestDisposition};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Generation, INodeNo, ReplyDirectory,
    ReplyDirectoryPlus, ReplyEmpty, Request,
};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_vfs::{
    ports::mount::{Fence, ServiceError},
    requests::{DirectoryStep, DirectoryStream},
};
use std::{
    ffi::OsStr,
    io,
    os::unix::ffi::OsStrExt,
    time::{Duration, UNIX_EPOCH},
};

impl KernelFilesystem {
    pub(super) fn read_directory(
        &self,
        req: &Request,
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        reply: ReplyDirectory,
    ) {
        let Some((permit, reply)) =
            self.receive_reply(Opcode::Readdir, 0, reply, ReplyDirectory::error)
        else {
            return;
        };
        let mount = self.queue.identity();
        let services = self.services.clone();
        let fence = self.fence.clone();
        let identity = self.identity;
        let request = req.unique().0;
        self.serve(
            permit,
            Box::pin(async move {
                let input = KernelInput::Directory {
                    inode: inode.0,
                    handle: handle.0,
                    offset,
                };
                let prepared = async {
                    let serial = identity
                        .serial(inode)
                        .map_err(|error| io::Error::from_raw_os_error(error.code()))?;
                    let services = services.request(&fence)?;
                    Ok::<_, ServiceError>(
                        DirectoryStream::prepare(
                            services, mount, request, serial, handle.0, offset, false,
                        )
                        .await,
                    )
                }
                .await;
                match prepared {
                    Ok(Ok(stream)) => enumerate(reply, stream, identity, &fence).await,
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
                        terminal::directory(&fence, failure).await
                    }
                    // The typed failure still owns whatever was acquired.
                    Ok(Err(failure)) if failure.fenced() => {
                        reply.error(terminal::STOPPED);
                        terminal::directory(&fence, failure).await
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
    pub(super) fn read_directory_plus(
        &self,
        req: &Request,
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        reply: ReplyDirectoryPlus,
    ) {
        let Some((permit, reply)) =
            self.receive_reply(Opcode::Readdirplus, 0, reply, ReplyDirectoryPlus::error)
        else {
            return;
        };
        let mount = self.queue.identity();
        let services = self.services.clone();
        let fence = self.fence.clone();
        let identity = self.identity;
        let request = req.unique().0;
        self.serve(
            permit,
            Box::pin(async move {
                let input = KernelInput::Directory {
                    inode: inode.0,
                    handle: handle.0,
                    offset,
                };
                let prepared = async {
                    let serial = identity
                        .serial(inode)
                        .map_err(|error| io::Error::from_raw_os_error(error.code()))?;
                    let services = services.request(&fence)?;
                    Ok::<_, ServiceError>(
                        DirectoryStream::prepare(
                            services, mount, request, serial, handle.0, offset, true,
                        )
                        .await,
                    )
                }
                .await;
                match prepared {
                    Ok(Ok(stream)) => {
                        enumerate_plus(
                            reply,
                            stream,
                            identity,
                            Generation(mount.owner_id()),
                            &fence,
                        )
                        .await
                    }
                    Ok(Err(failure)) if failure.rewound() => {
                        reply.error(Errno::EINVAL);
                        RequestDisposition::Complete
                    }
                    Ok(Err(failure)) if failure.stale() => {
                        reply.error(Errno::ESTALE);
                        terminal::directory(&fence, failure).await
                    }
                    Ok(Err(failure)) if failure.fenced() => {
                        reply.error(terminal::STOPPED);
                        terminal::directory(&fence, failure).await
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
        let mount = self.queue.identity();
        let services = self.services.clone();
        let fence = self.fence.clone();
        let serial = self.identity.serial(inode);
        let request = req.unique().0;
        self.serve(
            permit,
            Box::pin(async move {
                let outcome = async {
                    let serial =
                        serial.map_err(|error| io::Error::from_raw_os_error(error.code()))?;
                    let services = services.request(&fence)?;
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
    mut reply: ReplyDirectory,
    mut stream: DirectoryStream,
    identity: Identity,
    fence: &Fence,
) -> RequestDisposition {
    let mut reply_bytes = 0;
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
        let mut conversion_error = None;
        for (entry, cookie) in batch.entries() {
            let inode = match identity.inode(entry.serial) {
                Ok(inode) => inode,
                Err(error) => {
                    conversion_error = Some(error);
                    break;
                }
            };
            let kind = match entry.kind {
                InodeKind::Directory => FileType::Directory,
                InodeKind::RegularFile => FileType::RegularFile,
                InodeKind::Symlink => FileType::Symlink,
            };
            if add(
                &mut reply,
                &mut reply_bytes,
                inode,
                cookie,
                kind,
                OsStr::from_bytes(&entry.name),
            ) {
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
    reply: &mut ReplyDirectory,
    used: &mut usize,
    inode: INodeNo,
    cookie: u64,
    kind: FileType,
    name: &OsStr,
) -> bool {
    // Pinned fuse_dirent has two u64s and two u32s; fuser pads each entry to8.
    // This bounds our reply even if the kernel offers a larger buffer. It does
    // not limit directory size: the last published cookie resumes the next call.
    let size = (24 + name.as_bytes().len()).next_multiple_of(8);
    if size > layerfs_overlay::READ_WINDOW - *used {
        return true;
    }
    if reply.add(inode, cookie, kind, name) {
        return true;
    }
    *used += size;
    false
}
fn stub_attr(ino: INodeNo, kind: FileType) -> FileAttr {
    FileAttr {
        ino,
        size: 0,
        blocks: 0,
        atime: UNIX_EPOCH,
        mtime: UNIX_EPOCH,
        ctime: UNIX_EPOCH,
        crtime: UNIX_EPOCH,
        kind,
        perm: if kind == FileType::Directory { 0o755 } else { 0 },
        nlink: 0,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}
async fn enumerate_plus(
    mut reply: ReplyDirectoryPlus,
    mut stream: DirectoryStream,
    identity: Identity,
    generation: Generation,
    fence: &Fence,
) -> RequestDisposition {
    let mut reply_bytes = 0;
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
        let attr = stub_attr(inode, FileType::Directory);
        if add_plus(
            &mut reply,
            &mut reply_bytes,
            inode,
            cookie,
            OsStr::new(name),
            &Duration::ZERO,
            &attr,
            Generation(0),
        ) {
            reply.ok();
            return RequestDisposition::Complete;
        }
    }
    loop {
        let mut batch = match stream.next().await {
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
        let handed_out = batch.publishes();
        let mut accepted = 0;
        let mut conversion_error = None;
        for (entry, cookie) in batch.entries() {
            let inode = match identity.inode(entry.serial) {
                Ok(inode) => inode,
                Err(error) => {
                    conversion_error = Some(error);
                    break;
                }
            };
            let kind = match entry.kind {
                InodeKind::Directory => FileType::Directory,
                InodeKind::RegularFile => FileType::RegularFile,
                InodeKind::Symlink => FileType::Symlink,
            };
            let (ttl, attr, gen) = match (handed_out, entry.stat.as_ref()) {
                (true, Some(stat)) => match identity.attributes(stat) {
                    Ok(attr) => (TTL, attr, generation),
                    Err(error) => {
                        conversion_error = Some(error);
                        break;
                    }
                },
                // Reused already-published reply or missing stat: set nodeid 0
                // so the kernel skips nlookup refcount instantiation.
                _ => (Duration::ZERO, stub_attr(INodeNo(0), kind), Generation(0)),
            };
            if add_plus(
                &mut reply,
                &mut reply_bytes,
                inode,
                cookie,
                OsStr::from_bytes(&entry.name),
                &ttl,
                &attr,
                gen,
            ) {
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
        if handed_out {
            batch.adopt(accepted);
        }
        stream = match batch.accept(accepted).await {
            Ok(stream) => stream,
            Err(error) => {
                reply.error(terminal::errno(error.fenced(), error.stale()));
                return terminal::directory(fence, error).await;
            }
        };
    }
}
#[allow(clippy::too_many_arguments)]
fn add_plus(
    reply: &mut ReplyDirectoryPlus,
    used: &mut usize,
    inode: INodeNo,
    cookie: u64,
    name: &OsStr,
    ttl: &Duration,
    attr: &FileAttr,
    generation: Generation,
) -> bool {
    // Pinned fuse_direntplus is 128-byte fuse_entry_out + 24-byte fuse_dirent
    // + name, padded to 8 bytes.
    let size = (152 + name.as_bytes().len()).next_multiple_of(8);
    if size > layerfs_overlay::READ_WINDOW - *used {
        return true;
    }
    if reply.add(inode, cookie, name, ttl, attr, generation) {
        return true;
    }
    *used += size;
    false
}
