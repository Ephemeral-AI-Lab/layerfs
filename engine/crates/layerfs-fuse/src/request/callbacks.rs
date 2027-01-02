//! Borrowed kernel input enters fixed receive accounting before owned copies.
use super::{
    accounting::Opcode,
    directory::DirectoryReply,
    failure::{failed, KernelInput},
    mutation::{Appended, MutationReply, Writeout},
    reply::ReadReply,
    state::KernelFilesystem,
};
use crate::RequestDisposition;
use fuser::{
    AccessFlags, BsdFileFlags, CopyFileRangeFlags, Errno, FileHandle, Filesystem, INodeNo,
    IoctlFlags, KernelConfig, LockOwner, OpenAccMode, OpenFlags, PollEvents, PollFlags,
    PollNotifier, RenameFlags, ReplyAttr, ReplyBmap, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyIoctl, ReplyLock, ReplyLseek, ReplyOpen,
    ReplyPoll, ReplyStatfs, ReplyWrite, ReplyXattr, Request, TimeOrNow, WriteFlags,
};
use layerfs_content::filesystem::PathName;
use layerfs_vfs::requests::{
    create, flush, link, remove, rename, unsupported,
    write::{self, AttributeChange, Stamp},
    Declined, MutationInput,
};
use layerfs_vfs::{KernelReadOperation, Position};
use std::{ffi::OsStr, io, os::unix::ffi::OsStrExt, path::Path, time::SystemTime};

/// FLUSH, FSYNC and FSYNCDIR: the declared answer, with no work.
fn unsynchronized() -> Errno {
    match flush::synchronize() {
        flush::Synchronize::NotImplemented => Errno::ENOSYS,
    }
}
/// `ENOSYS` for a request no capability was negotiated for.
fn absent() -> Errno {
    match unsupported::absent() {
        unsupported::Absent::NotImplemented => Errno::ENOSYS,
    }
}
impl KernelFilesystem {
    /// The engine's descriptor a request names. Only a writeback mount has
    /// them: on any other the kernel opens files without asking (`open`), its
    /// handles name nothing, and the reference its lookups hold until FORGET
    /// says that a file is in use.
    fn descriptor(&self, handle: FileHandle) -> Option<u64> {
        self.shared.writeback.then_some(handle.0)
    }
}

impl Filesystem for KernelFilesystem {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        let negotiated = crate::mount::negotiate(config, self.shared.writeback)?;
        self.negotiation
            .set(negotiated)
            .map_err(|_| io::Error::other("duplicate kernel initialization"))
    }
    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let _timed = self.shared.accounting.timed(Opcode::Lookup);
        if name.as_bytes().len() > 255 {
            return self.refuse(
                Opcode::Lookup,
                reply,
                ReplyEntry::error,
                Errno::ENAMETOOLONG,
            );
        }
        let Some((permit, reply)) = self.receive_request(
            Opcode::Lookup,
            ReadReply::Entry(reply),
            name.as_bytes().len(),
        ) else {
            return;
        };
        let Some((parent, reply)) = self.serial(parent, reply, ReadReply::error) else {
            return;
        };
        let name = match PathName::from_bytes(name.as_bytes()) {
            Ok(name) => name,
            Err(_) => return self.refused(reply, ReadReply::error, Errno::EINVAL),
        };
        self.submit(
            permit,
            req.unique().0,
            parent,
            None,
            KernelReadOperation::Lookup { parent, name },
            reply,
        );
    }
    fn forget(&self, req: &Request, inode: INodeNo, count: u64) {
        let _timed = self.shared.accounting.timed(Opcode::Forget);
        self.forget_unit(req.unique().0, inode, count);
    }
    fn getattr(&self, req: &Request, inode: INodeNo, handle: Option<FileHandle>, reply: ReplyAttr) {
        let _timed = self.shared.accounting.timed(Opcode::Getattr);
        let Some((permit, reply)) =
            self.receive_request(Opcode::Getattr, ReadReply::Attr(reply), 0)
        else {
            return;
        };
        let Some((serial, reply)) = self.serial(inode, reply, ReadReply::error) else {
            return;
        };
        self.submit(
            permit,
            req.unique().0,
            serial,
            handle.and_then(|handle| self.descriptor(handle)),
            KernelReadOperation::Getattr { serial },
            reply,
        );
    }
    fn readlink(&self, req: &Request, inode: INodeNo, reply: ReplyData) {
        let _timed = self.shared.accounting.timed(Opcode::Readlink);
        let Some((permit, reply)) =
            self.receive_request(Opcode::Readlink, ReadReply::Link(reply), 0)
        else {
            return;
        };
        let Some((serial, reply)) = self.serial(inode, reply, ReadReply::error) else {
            return;
        };
        self.submit(
            permit,
            req.unique().0,
            serial,
            None,
            KernelReadOperation::Data { serial },
            reply,
        );
    }
    fn open(&self, req: &Request, inode: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let _timed = self.shared.accounting.timed(Opcode::Open);
        // `ENOSYS` is sticky: the kernel opens every later file by itself,
        // keeps its pages (`FOPEN_KEEP_CACHE`) and sends no RELEASE for it.
        // A writeback mount needs each: its drain opens the files that are
        // open for writing.
        if !self.shared.writeback {
            return self.refuse(Opcode::Open, reply, ReplyOpen::error, absent());
        }
        let Some((permit, reply)) =
            self.receive_request(Opcode::Open, ReadReply::Open(reply, false), 0)
        else {
            return;
        };
        let Some((serial, reply)) = self.serial(inode, reply, ReadReply::error) else {
            return;
        };
        // The descriptor's access mode is its engine custody. O_TRUNC arrives
        // separately as a size-0 SETATTR; O_APPEND arrives with each WRITE.
        self.submit(
            permit,
            req.unique().0,
            serial,
            None,
            KernelReadOperation::Open {
                serial,
                writable: flags.acc_mode() != OpenAccMode::O_RDONLY,
            },
            reply,
        );
    }
    fn read(
        &self,
        req: &Request,
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Read);
        self.shared.accounting.read_size(size);
        if offset == 0 && size != 0 && !self.shared.writeback {
            self.shared.traversal.read(req.pid(), inode);
        }
        let Some((permit, reply)) =
            self.receive_request(Opcode::Read, ReadReply::Data(reply, offset, size), 0)
        else {
            return;
        };
        if size as usize > layerfs_overlay::READ_WINDOW {
            return self.refused(reply, ReadReply::error, Errno::EINVAL);
        }
        let Some((serial, reply)) = self.serial(inode, reply, ReadReply::error) else {
            return;
        };
        self.submit(
            permit,
            req.unique().0,
            serial,
            self.descriptor(handle),
            KernelReadOperation::Data { serial },
            reply,
        );
    }
    fn release(
        &self,
        req: &Request,
        inode: INodeNo,
        handle: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Release);
        // The close of a file that CREATE opened before the first OPEN was
        // answered; CREATE recorded no descriptor.
        let Some(handle) = self.descriptor(handle) else {
            return self.inline(Opcode::Release, reply, ReplyEmpty::error, ReplyEmpty::ok);
        };
        let Some((permit, reply)) =
            self.receive_reply(Opcode::Release, 0, reply, ReplyEmpty::error)
        else {
            return;
        };
        let serial = self.shared.identity.serial(inode);
        let shared = self.shared.clone();
        let request = req.unique().0;
        self.serve(
            permit,
            Box::pin(async move {
                let mount = shared.mount;
                let outcome = async {
                    let serial =
                        serial.map_err(|error| io::Error::from_raw_os_error(error.code()))?;
                    let services = shared.request()?;
                    drop(services.close_file(mount, serial, handle).await?);
                    Ok::<_, layerfs_vfs::ports::mount::ServiceError>(())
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
                                handle,
                                directory: false,
                            },
                            error,
                        )
                    }
                }
            }),
        );
    }
    fn opendir(&self, req: &Request, inode: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        let _timed = self.shared.accounting.timed(Opcode::Opendir);
        let Some((permit, reply)) =
            self.receive_request(Opcode::Opendir, ReadReply::Open(reply, true), 0)
        else {
            return;
        };
        let Some((serial, reply)) = self.serial(inode, reply, ReadReply::error) else {
            return;
        };
        self.submit(
            permit,
            req.unique().0,
            serial,
            None,
            KernelReadOperation::Opendir { serial },
            reply,
        );
    }
    fn readdir(
        &self,
        req: &Request,
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        reply: ReplyDirectory,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Readdir);
        self.read_directory(req, inode, handle, offset, DirectoryReply::Names(reply));
    }
    fn readdirplus(
        &self,
        req: &Request,
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        reply: ReplyDirectoryPlus,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Readdirplus);
        if self.shared.writeback {
            return self.refuse(
                Opcode::Readdirplus,
                reply,
                ReplyDirectoryPlus::error,
                absent(),
            );
        }
        self.read_directory(req, inode, handle, offset, DirectoryReply::Plus(reply));
    }
    fn releasedir(
        &self,
        req: &Request,
        inode: INodeNo,
        handle: FileHandle,
        _: OpenFlags,
        reply: ReplyEmpty,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Releasedir);
        self.release_directory(req, inode, handle, reply);
    }

    // Declared in requests/flush.rs: nothing is buffered here to flush and
    // no durability is claimed. `ENOSYS` is sticky per connection: the kernel
    // answers every later one itself, with success. On a writeback mount the
    // kernel writes its dirty pages out (and reports a refused write-out to
    // the caller) before it would send FLUSH or FSYNC, so the answer stays.
    fn flush(&self, _: &Request, _: INodeNo, _: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        let _timed = self.shared.accounting.timed(Opcode::Flush);
        self.refuse(Opcode::Flush, reply, ReplyEmpty::error, unsynchronized());
    }
    fn fsync(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        let _timed = self.shared.accounting.timed(Opcode::Fsync);
        self.refuse(Opcode::Fsync, reply, ReplyEmpty::error, unsynchronized());
    }
    fn fsyncdir(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        let _timed = self.shared.accounting.timed(Opcode::Fsyncdir);
        self.refuse(Opcode::Fsyncdir, reply, ReplyEmpty::error, unsynchronized());
    }
    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        let _timed = self.shared.accounting.timed(Opcode::Statfs);
        self.inline(
            Opcode::Statfs,
            reply,
            ReplyStatfs::error,
            super::inline::statfs,
        );
    }

    // The extended-attribute family is absent; ENOSYS is sticky per connection.
    fn setxattr(
        &self,
        _: &Request,
        _: INodeNo,
        _: &OsStr,
        _: &[u8],
        _: i32,
        _: u32,
        reply: ReplyEmpty,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Setxattr);
        self.refuse(Opcode::Setxattr, reply, ReplyEmpty::error, absent());
    }
    fn getxattr(&self, _: &Request, _: INodeNo, _: &OsStr, _: u32, reply: ReplyXattr) {
        let _timed = self.shared.accounting.timed(Opcode::Getxattr);
        self.refuse(Opcode::Getxattr, reply, ReplyXattr::error, absent());
    }
    fn listxattr(&self, _: &Request, _: INodeNo, _: u32, reply: ReplyXattr) {
        let _timed = self.shared.accounting.timed(Opcode::Listxattr);
        self.refuse(Opcode::Listxattr, reply, ReplyXattr::error, absent());
    }
    fn removexattr(&self, _: &Request, _: INodeNo, _: &OsStr, reply: ReplyEmpty) {
        let _timed = self.shared.accounting.timed(Opcode::Removexattr);
        self.refuse(Opcode::Removexattr, reply, ReplyEmpty::error, absent());
    }

    // Mutations: one atomic owner job each, replied from its published result.
    fn setattr(
        &self,
        req: &Request,
        inode: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        handle: Option<FileHandle>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Setattr);
        let serial = self.shared.identity.serial(inode);
        let by_path = size.is_some() && handle.is_none();
        let reply = MutationReply::Attr(reply, serial.unwrap_or(0), by_path);
        let Some((permit, reply)) =
            self.receive_reply(Opcode::Setattr, 0, reply, MutationReply::error)
        else {
            return;
        };
        let Some((serial, reply)) = self.serial(inode, reply, MutationReply::error) else {
            return;
        };
        let mtime = match mtime {
            None => None,
            Some(TimeOrNow::Now) => Some(Stamp::Processing),
            Some(TimeOrNow::SpecificTime(instant)) => match write::time(instant) {
                Some(time) => Some(Stamp::At(time)),
                None => return self.refused(reply, MutationReply::error, Errno::EINVAL),
            },
        };
        let change = AttributeChange {
            mode,
            owner: uid,
            group: gid,
            size,
            mtime,
        };
        // Only a size change travels through a descriptor.
        let handle = handle
            .filter(|_| size.is_some())
            .and_then(|handle| self.descriptor(handle));
        let identity = (self.shared.identity.uid, self.shared.identity.gid);
        self.mutate(
            permit,
            req.unique().0,
            serial,
            handle,
            None,
            reply,
            Box::new(move |now| {
                write::set_attributes(serial, handle.is_some(), identity, change, now)
            }),
        );
    }
    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _rdev: u32,
        reply: ReplyEntry,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Mknod);
        self.named(
            Opcode::Mknod,
            req.unique().0,
            parent,
            [name],
            0,
            None,
            MutationReply::Entry(reply, None),
            move |parent, [name], _| create::node(parent, name, mode).map(MutationInput::Named),
        );
    }
    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Mkdir);
        self.named(
            Opcode::Mkdir,
            req.unique().0,
            parent,
            [name],
            0,
            None,
            MutationReply::Entry(reply, None),
            move |parent, [name], _| Ok(MutationInput::Named(create::mkdir(parent, name, mode))),
        );
    }
    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _timed = self.shared.accounting.timed(Opcode::Unlink);
        self.named(
            Opcode::Unlink,
            req.unique().0,
            parent,
            [name],
            0,
            None,
            MutationReply::Done(reply),
            |parent, [name], _| Ok(MutationInput::Named(remove::unlink(parent, name))),
        );
    }
    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _timed = self.shared.accounting.timed(Opcode::Rmdir);
        self.named(
            Opcode::Rmdir,
            req.unique().0,
            parent,
            [name],
            0,
            None,
            MutationReply::Done(reply),
            |parent, [name], _| Ok(MutationInput::Named(remove::rmdir(parent, name))),
        );
    }
    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Symlink);
        let target = target.as_os_str().as_bytes();
        let page = self.negotiation.get().map_or(0, |value| value.page_size);
        // One page minus one is the longest target the kernel can read back;
        // a longer one is refused before its bytes are copied.
        if target.len() >= page as usize {
            return self.refuse(
                Opcode::Symlink,
                MutationReply::Entry(reply, None),
                MutationReply::error,
                crate::attributes::declined(Declined::TargetTooLong),
            );
        }
        let target = target.to_vec();
        self.named(
            Opcode::Symlink,
            req.unique().0,
            parent,
            [name],
            target.len(),
            None,
            MutationReply::Entry(reply, None),
            move |parent, [name], _| {
                create::symlink(parent, name, &target, page).map(MutationInput::Named)
            },
        );
    }
    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Rename);
        let identity = self.shared.identity;
        let flags = flags.bits();
        self.named(
            Opcode::Rename,
            req.unique().0,
            parent,
            [name, new_name],
            0,
            None,
            MutationReply::Done(reply),
            move |parent, [name, new_name], _| {
                let new_parent = Self::other(identity, new_parent)?;
                rename::rename(parent, name, new_parent, new_name, flags).map(MutationInput::Named)
            },
        );
    }
    fn link(
        &self,
        req: &Request,
        inode: INodeNo,
        new_parent: INodeNo,
        new_name: &OsStr,
        reply: ReplyEntry,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Link);
        let identity = self.shared.identity;
        let expected = identity.serial(inode).ok();
        self.named(
            Opcode::Link,
            req.unique().0,
            new_parent,
            [new_name],
            0,
            None,
            MutationReply::Entry(reply, expected),
            move |parent, [name], _| {
                let serial = Self::other(identity, inode)?;
                Ok(MutationInput::Named(link::link(serial, parent, name)))
            },
        );
    }
    fn write(
        &self,
        req: &Request,
        inode: INodeNo,
        handle: FileHandle,
        offset: u64,
        data: &[u8],
        flags: WriteFlags,
        file: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Write);
        self.shared.accounting.write_size(data.len());
        if data.len() > layerfs_overlay::WRITE_WINDOW {
            return self.refuse(Opcode::Write, reply, ReplyWrite::error, Errno::EINVAL);
        }
        // On a writeback mount every WRITE writes cached pages out: the
        // kernel owns the size and resolved O_APPEND itself, so the bytes go
        // where it says, with no mapped-store clip and no append handling.
        // A merge never changes a file it references (store-service
        // `live.rs`), so its cached size is never behind the Workspace's.
        // Without writeback, a store from a shared mapping carries the
        // per-request page-cache flag and is accepted as such, at its own
        // offset.
        let cached = !self.shared.writeback && flags.contains(WriteFlags::FUSE_WRITE_CACHE);
        // Without writeback the kernel resolved O_APPEND against the size it
        // caches, which a merged install can leave behind the Workspace's:
        // it refreshes no attributes before a write. The engine resolves it
        // at the file's end inside the job. The file's flags arrive with
        // every WRITE (ABI 7.9). A large write reaches here as sequential
        // windows under the kernel's inode lock (no async direct I/O is
        // negotiated), so each lands after the one before.
        let append = !self.shared.writeback && !cached && file.0 & libc::O_APPEND != 0;
        let appended = append.then(|| Appended {
            offset,
            pages: self.deferred.clone(),
        });
        // Only a write-out (a WRITE from cached pages) has no caller: a
        // direct WRITE's error is its writer's answer.
        let writeout = (self.shared.writeback && flags.contains(WriteFlags::FUSE_WRITE_CACHE))
            .then(|| self.shared.identity.serial(inode).ok())
            .flatten()
            .map(|serial| Writeout {
                serial,
                failures: self.writeouts.clone(),
            });
        let reply = MutationReply::Written(reply, data.len(), appended, writeout);
        let Some((permit, reply)) =
            self.receive_reply(Opcode::Write, data.len(), reply, MutationReply::error)
        else {
            return;
        };
        let Some((serial, reply)) = self.serial(inode, reply, MutationReply::error) else {
            return;
        };
        // The one copy of the window.
        if cached {
            self.shared.accounting.store_unit();
        }
        let position = if append {
            Position::End
        } else {
            Position::At(offset)
        };
        let input = write::write(position, data, cached);
        self.mutate(
            permit,
            req.unique().0,
            serial,
            self.descriptor(handle),
            None,
            reply,
            Box::new(move |_| input),
        );
    }
    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Create);
        let writable = OpenFlags(flags).acc_mode() != OpenAccMode::O_RDONLY;
        let open = self.shared.writeback.then_some(writable);
        self.named(
            Opcode::Create,
            req.unique().0,
            parent,
            [name],
            0,
            open,
            MutationReply::Created(reply, open.is_some()),
            move |parent, [name], _| Ok(MutationInput::Named(create::create(parent, name, mode))),
        );
    }
    // Preallocation and in-kernel range copies are not implemented: the kernel
    // remembers the answer and copies through ordinary READ and WRITE instead.
    fn fallocate(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        _: u64,
        _: u64,
        _: i32,
        reply: ReplyEmpty,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Fallocate);
        self.refuse(Opcode::Fallocate, reply, ReplyEmpty::error, absent());
    }
    fn copy_file_range(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        _: u64,
        _: INodeNo,
        _: FileHandle,
        _: u64,
        _: u64,
        _: CopyFileRangeFlags,
        reply: ReplyWrite,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::CopyFileRange);
        self.refuse(Opcode::CopyFileRange, reply, ReplyWrite::error, absent());
    }

    // No capability for these is negotiated; the kernel keeps them local or
    // falls back. ENOSYS states that explicitly rather than by default.
    fn access(&self, _: &Request, _: INodeNo, _: AccessFlags, reply: ReplyEmpty) {
        let _timed = self.shared.accounting.timed(Opcode::Access);
        self.refuse(Opcode::Access, reply, ReplyEmpty::error, absent());
    }
    fn getlk(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        _: LockOwner,
        _: u64,
        _: u64,
        _: i32,
        _: u32,
        reply: ReplyLock,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Getlk);
        self.refuse(Opcode::Getlk, reply, ReplyLock::error, absent());
    }
    fn setlk(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        _: LockOwner,
        _: u64,
        _: u64,
        _: i32,
        _: u32,
        _: bool,
        reply: ReplyEmpty,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Setlk);
        self.refuse(Opcode::Setlk, reply, ReplyEmpty::error, absent());
    }
    fn bmap(&self, _: &Request, _: INodeNo, _: u32, _: u64, reply: ReplyBmap) {
        let _timed = self.shared.accounting.timed(Opcode::Bmap);
        self.refuse(Opcode::Bmap, reply, ReplyBmap::error, absent());
    }
    fn ioctl(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        _: IoctlFlags,
        _: u32,
        _: &[u8],
        _: u32,
        reply: ReplyIoctl,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Ioctl);
        self.refuse(Opcode::Ioctl, reply, ReplyIoctl::error, absent());
    }
    fn poll(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        _: PollNotifier,
        _: PollEvents,
        _: PollFlags,
        reply: ReplyPoll,
    ) {
        let _timed = self.shared.accounting.timed(Opcode::Poll);
        self.refuse(Opcode::Poll, reply, ReplyPoll::error, absent());
    }
    fn lseek(&self, _: &Request, _: INodeNo, _: FileHandle, _: i64, _: i32, reply: ReplyLseek) {
        let _timed = self.shared.accounting.timed(Opcode::Lseek);
        self.refuse(Opcode::Lseek, reply, ReplyLseek::error, absent());
    }
}
