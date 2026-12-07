//! Deferred kernel enumeration and exact descriptor release.
use super::{
    accounting::Opcode,
    failure::{failed, KernelInput},
    terminal, KernelFilesystem,
};
use crate::{attributes::Identity, RequestDisposition};
use fuser::{Errno, FileHandle, FileType, INodeNo, ReplyDirectory, ReplyEmpty, Request};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_vfs::{
    ports::mount::{Fence, ServiceError},
    requests::{DirectoryStep, DirectoryStream},
    KernelDirectoryBudget,
};
use std::{ffi::OsStr, io, os::unix::ffi::OsStrExt};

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
        let reply_cap = reply.capacity().min(layerfs_overlay::READ_WINDOW);
        let initial_dots = match offset {
            0 => 2 * 32,
            1 => 32,
            _ => 0,
        };
        let initial_budget = KernelDirectoryBudget {
            bytes: reply_cap.saturating_sub(initial_dots),
            entry_overhead: 24,
            align: 8,
        };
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
                        DirectoryStream::prepare_with_budget(
                            services,
                            mount,
                            request,
                            serial,
                            handle.0,
                            offset,
                            false,
                            Some(initial_budget),
                        )
                        .await,
                    )
                }
                .await;
                match prepared {
                    Ok(Ok(stream)) => enumerate(reply, reply_cap, stream, identity, &fence).await,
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
    reply_cap: usize,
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
            reply_cap,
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
    stream.set_budget(KernelDirectoryBudget {
        bytes: reply_cap.saturating_sub(reply_bytes),
        entry_overhead: 24,
        align: 8,
    });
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
                reply_cap,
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
    reply_cap: usize,
    used: &mut usize,
    inode: INodeNo,
    cookie: u64,
    kind: FileType,
    name: &OsStr,
) -> bool {
    // Pinned fuse_dirent has two u64s and two u32s; fuser pads each entry to 8.
    // This bounds our reply to `reply_cap` (which is at most READ_WINDOW). It
    // does not limit directory size: the last published cookie resumes the next
    // call.
    let size = (24 + name.as_bytes().len()).next_multiple_of(8);
    if size > reply_cap - *used {
        return true;
    }
    if reply.add(inode, cookie, kind, name) {
        return true;
    }
    *used += size;
    false
}
