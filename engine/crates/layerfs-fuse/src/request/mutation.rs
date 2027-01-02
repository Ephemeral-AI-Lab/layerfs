//! Mutating callbacks: owned bounded input, one decided plan, one reply attempt.
use super::{
    accounting::Opcode,
    failure::{failed, KernelInput},
    reply::{attributes_ttl, name_ttl, open_flags, TTL},
    state::{KernelFilesystem, Shared},
    terminal,
};
use crate::{
    attributes::{declined, Identity},
    request::coherence::{self, published},
    session::{Deferred, Writeouts},
    RequestDisposition, RequestOwner,
};
use fuser::{
    Errno, FileAttr, FileHandle, Generation, INodeNo, ReplyAttr, ReplyCreate, ReplyEmpty,
    ReplyEntry, ReplyWrite,
};
use layerfs_content::filesystem::PathName;
use layerfs_vfs::{
    ports::mount::{RequestServices, ServiceError},
    requests::{write::time, Declined, KernelMutation, MutationInput, MutationRequest, Published},
};
use layerfs_vfs::{Refusal, Time};
use std::{ffi::OsStr, io, os::unix::ffi::OsStrExt, sync::Arc, time::SystemTime};

pub(super) enum MutationReply {
    /// MKNOD, MKDIR, SYMLINK and LINK; LINK names the serial it must bind.
    Entry(ReplyEntry, Option<u64>),
    /// CREATE, and whether the reply hands over a descriptor.
    Created(ReplyCreate, bool),
    /// SETATTR of this serial, and whether it is a new size without a
    /// descriptor: an open with `O_TRUNC`, or `truncate`.
    Attr(ReplyAttr, u64, bool),
    /// WRITE of this many request bytes; an `O_APPEND` write also carries
    /// the offset the kernel copied its bytes to, and a writeback mount's
    /// write-out the record an error answer enters.
    Written(ReplyWrite, usize, Option<Appended>, Option<Writeout>),
    Done(ReplyEmpty),
}
/// An `O_APPEND` WRITE: the kernel's offset (its cached size) and the page
/// invalidations its reply may owe.
pub(super) struct Appended {
    pub offset: u64,
    pub pages: Deferred,
}
/// A writeback mount's write-out (a WRITE carrying `FUSE_WRITE_CACHE`): the
/// kernel writes cached pages out and has no caller to return an error to
/// but the next `fsync` or `msync` (`errseq`), or a `close` no drain's own
/// `fsync` came before, so an error answer also records the serial for the
/// next Commit, whose refusal is the report that cannot be missed.
pub(super) struct Writeout {
    pub serial: u64,
    pub failures: Writeouts,
}
/// The values one successful reply carries, composed before it is consumed.
enum Composed {
    Nothing,
    Count(u32),
    Attributes(FileAttr),
    Opened(FileAttr, u64),
}
/// The builder runs at processing with the time assigned there.
pub(super) type Build = Box<dyn FnOnce(Time) -> Result<MutationInput, Declined> + Send>;

impl MutationReply {
    pub fn error(self, error: Errno) {
        match self {
            Self::Entry(reply, _) => reply.error(error),
            Self::Created(reply, _) => reply.error(error),
            Self::Attr(reply, ..) => reply.error(error),
            Self::Written(reply, _, _, writeout) => {
                if let Some(writeout) = writeout {
                    writeout.failures.refused(writeout.serial);
                }
                reply.error(error)
            }
            Self::Done(reply) => reply.error(error),
        }
    }
    /// Every value comes from the publishing job's own result. A reply that
    /// cannot be composed from it is an error for the caller and a retained
    /// request; nothing is synthesized from the request's inputs.
    fn compose(&self, value: &Published<'_>, identity: Identity) -> Result<Composed, ServiceError> {
        let attributes = |expected| -> Result<FileAttr, ServiceError> {
            let stat = published(value, expected)?;
            identity
                .attributes(stat)
                .map_err(|errno| io::Error::from_raw_os_error(errno.code()).into())
        };
        Ok(match self {
            Self::Done(_) => Composed::Nothing,
            Self::Written(_, requested, ..) => Composed::Count(
                coherence::written(*requested)
                    .map_err(|_| io::Error::other("kernel write count"))?,
            ),
            Self::Attr(_, serial, _) => Composed::Attributes(attributes(Some(*serial))?),
            Self::Entry(_, expected) => Composed::Attributes(attributes(*expected)?),
            Self::Created(_, false) => Composed::Opened(attributes(None)?, 0),
            Self::Created(_, true) => {
                let handle = value
                    .file
                    .ok_or_else(|| io::Error::other("created file has no descriptor"))?;
                Composed::Opened(attributes(Some(handle.serial()))?, handle.owner_id())
            }
        })
    }
    fn serve(
        self,
        services: Arc<dyn RequestServices>,
        shared: &Shared,
        request: MutationRequest,
    ) -> RequestDisposition {
        let generation = Generation(request.mount.owner_id());
        let serial = request.protected;
        let mutation = match KernelMutation::perform(services, request) {
            Ok(mutation) => mutation,
            Err(failure) => {
                self.error(terminal::errno(failure.fenced(), false));
                return terminal::mutation(&shared.fence, failure);
            }
        };
        let composed = match mutation.value() {
            Ok(value) => self.compose(&value, shared.identity),
            Err(reason) => {
                // Nothing was published: no ticket, only the source to release.
                let error = match (&self, &reason) {
                    // A merge took the file away after the kernel looked up its
                    // path. At `ESTALE` it does so again, and the open gets
                    // the file that is there now.
                    (Self::Attr(_, _, true), Declined::Refused(Refusal::Missing)) => Errno::ESTALE,
                    _ => declined(reason),
                };
                self.error(error);
                return coherence::attempted(mutation);
            }
        };
        match (self, composed) {
            (reply, Err(reason)) => {
                reply.error(Errno::EIO);
                return coherence::retained(mutation.retain(reason));
            }
            (Self::Done(reply), Ok(_)) => reply.ok(),
            (Self::Written(reply, requested, appended, _), Ok(Composed::Count(count))) => {
                reply.written(count);
                // The daemon placed an appending write at the Workspace's end.
                // The kernel copied it into its cached pages at the end it
                // caches, which a merged install can leave behind; if the two
                // differ, those pages are wrong and are dropped after this
                // reply. The kernel's size follows its next attribute read.
                if let (
                    Some(appended),
                    Ok(Published {
                        stat: Some(stat), ..
                    }),
                ) = (appended, mutation.value())
                {
                    if Some(stat.logical_len) != appended.offset.checked_add(requested as u64) {
                        appended.pages.pages(serial);
                    }
                }
            }
            (Self::Attr(reply, ..), Ok(Composed::Attributes(attributes))) => {
                let outgoing = mutation.value().is_ok_and(|value| value.outgoing);
                reply.attr(&attributes_ttl(outgoing, attributes.kind), &attributes)
            }
            (Self::Entry(reply, _), Ok(Composed::Attributes(attributes))) => reply.entry_with_ttls(
                &TTL,
                &name_ttl(shared.writeback, false, attributes.kind),
                &attributes,
                generation,
            ),
            // The library has one lifetime for the name and the attributes of
            // a file CREATE made; a name that grew old is the one that is wrong.
            (Self::Created(reply, _), Ok(Composed::Opened(attributes, handle))) => reply.created(
                &name_ttl(shared.writeback, false, attributes.kind),
                &attributes,
                generation,
                FileHandle(handle),
                open_flags(),
            ),
            (reply, Ok(_)) => {
                reply.error(Errno::EIO);
                return coherence::retained(
                    mutation.retain(io::Error::other("kernel reply composition").into()),
                );
            }
        }
        coherence::attempted(mutation)
    }
}
impl KernelFilesystem {
    /// Runs one admitted mutation on the receive loop that took it. Its input is
    /// built at processing, so every stored time is assigned there.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn mutate(
        &self,
        permit: RequestOwner,
        request: u64,
        protected: u64,
        handle: Option<u64>,
        open: Option<bool>,
        reply: MutationReply,
        build: Build,
    ) {
        let shared = self.shared.clone();
        self.serve(
            permit,
            Box::pin(async move {
                let Some(now) = time(SystemTime::now()) else {
                    reply.error(Errno::EIO);
                    return RequestDisposition::Complete;
                };
                let input = match build(now) {
                    Ok(input) => input,
                    Err(reason) => {
                        reply.error(declined(reason));
                        return RequestDisposition::Complete;
                    }
                };
                let services = match shared.request() {
                    Ok(services) => services,
                    Err(error) => {
                        reply.error(Errno::EIO);
                        return failed(
                            request,
                            shared.mount,
                            KernelInput::Mutation {
                                protected,
                                handle,
                                input,
                            },
                            error,
                        );
                    }
                };
                let request = MutationRequest {
                    mount: shared.mount,
                    request,
                    protected,
                    handle,
                    input,
                    open,
                    now,
                };
                reply.serve(services, &shared, request)
            }),
        );
    }
    /// A mutation addressed by a parent and one or two names. Names are
    /// checked and copied on the receive loop; `build` receives them owned.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn named<const N: usize>(
        &self,
        opcode: Opcode,
        request: u64,
        parent: INodeNo,
        names: [&OsStr; N],
        extra: usize,
        open: Option<bool>,
        reply: MutationReply,
        build: impl FnOnce(u64, [PathName; N], Time) -> Result<MutationInput, Declined> + Send + 'static,
    ) {
        if names.iter().any(|name| name.as_bytes().len() > 255) {
            return self.refuse(opcode, reply, MutationReply::error, Errno::ENAMETOOLONG);
        }
        let bytes = extra + names.iter().map(|name| name.len()).sum::<usize>();
        let Some((permit, reply)) = self.receive_reply(opcode, bytes, reply, MutationReply::error)
        else {
            return;
        };
        let Some((parent, reply)) = self.serial(parent, reply, MutationReply::error) else {
            return;
        };
        let mut owned = Vec::with_capacity(N);
        for name in names {
            match PathName::from_bytes(name.as_bytes()) {
                Ok(name) => owned.push(name),
                Err(_) => return self.refused(reply, MutationReply::error, Errno::EINVAL),
            }
        }
        let Ok(owned) = <[PathName; N]>::try_from(owned) else {
            return self.refused(reply, MutationReply::error, Errno::EINVAL);
        };
        self.mutate(
            permit,
            request,
            parent,
            None,
            open,
            reply,
            Box::new(move |now| build(parent, owned, now)),
        );
    }
    /// A second inode number of the same request, such as a rename's
    /// destination parent, as a definite refusal when it denotes nothing.
    pub(super) fn other(identity: Identity, inode: INodeNo) -> Result<u64, Declined> {
        identity
            .serial(inode)
            .map_err(|_| Declined::Refused(Refusal::Missing))
    }
}
