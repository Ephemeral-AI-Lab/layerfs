//! One kernel enumeration request: reading visits, the reply's accepted
//! prefix, one publishing visit. Nothing is held in the engine between them
//! or after the reply.
use crate::ports::mount::{BaseDemandFailed, Fenced, RequestServices, ServiceError};
use crate::{KernelDirectoryBatch, KernelDirectoryEntry, KernelDirectoryWindow, ViewStat};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_overlay::{
    KernelDirectoryAttribute, KernelDirectoryAttributeCandidate, KernelDirectoryRead, KernelMount,
    OverlayError, PAGE_ROWS,
};
use std::{fmt, sync::Arc};

/// One kernel READDIR on an open directory handle. It owns plain values
/// only: the window its last reading visit returned and the parent for `..`.
pub struct DirectoryStream {
    services: Arc<dyn RequestServices>,
    mount: KernelMount,
    request: u64,
    serial: u64,
    handle: u64,
    offset: u64,
    parent: Option<u64>,
    window: Option<KernelDirectoryWindow>,
    /// The reply shows each entry's facts (READDIRPLUS).
    attributes: bool,
    /// The most names the next window visits.
    names: usize,
    ended: bool,
}
pub struct DirectoryBatch {
    stream: DirectoryStream,
    batch: KernelDirectoryBatch,
}
/// One reply's entries, or the end of the enumeration: each owns a window
/// whose size dwarfs the state beside it, so both are boxed.
pub enum DirectoryStep {
    Batch(Box<DirectoryBatch>),
    End(Box<DirectoryStream>),
}
/// The request's offset was handed out before its handle was last listed
/// from offset 0 over published replies. The visit recorded nothing.
#[derive(Clone, Copy, Debug)]
struct Rewound;
impl fmt::Display for Rewound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("directory offset from before the handle's rewind")
    }
}
impl std::error::Error for Rewound {}
/// The exact failed step and the request's identity. Nothing is owned in the
/// engine: a reading visit records nothing, and a publication that failed
/// or whose outcome is unknown is never repeated.
pub struct DirectoryFailure {
    pub reason: ServiceError,
    pub provider: Option<ServiceError>,
    stream: DirectoryStream,
    batch: Option<KernelDirectoryBatch>,
    prefix: Option<(usize, bool)>,
}
impl DirectoryFailure {
    fn new(
        reason: ServiceError,
        stream: DirectoryStream,
        batch: Option<KernelDirectoryBatch>,
    ) -> Self {
        let provider = match stream.services.provider_failure() {
            Ok(error) => error,
            Err(error) => Some(error),
        };
        Self {
            reason,
            provider,
            stream,
            batch,
            prefix: None,
        }
    }
    pub const fn mount(&self) -> KernelMount {
        self.stream.mount
    }
    pub const fn request(&self) -> u64 {
        self.stream.request
    }
    /// The batch whose reply conversion or publication failed.
    pub fn offered(&self) -> Option<&KernelDirectoryBatch> {
        self.batch.as_ref()
    }
    /// Requested accepted count and whether the publication port was invoked.
    /// Actual admission/effect is described by the original service outcome.
    pub const fn prefix(&self) -> Option<(usize, bool)> {
        self.prefix
    }
    fn with_prefix(mut self, accepted: usize, attempted: bool) -> Self {
        self.prefix = Some((accepted, attempted));
        self
    }
    /// The mount's stopped fence refused the failed step before its attempt.
    pub fn fenced(&self) -> bool {
        self.reason.is::<Fenced>()
    }
    /// The failed step was a base demand of this request alone.
    pub fn base_demand(&self) -> Option<&BaseDemandFailed> {
        self.reason.downcast_ref()
    }
    /// The offset is from before the handle's last rewind: an invalid
    /// argument of this request, and no failure of the mount.
    pub fn rewound(&self) -> bool {
        self.reason.is::<Rewound>()
    }
    /// The open directory's serial is one an install dropped
    /// ([`crate::ports::stale`]): ESTALE for this request alone.
    pub fn stale(&self) -> bool {
        crate::ports::mount::stale(&self.reason)
    }
    /// Ends an enumeration that was fenced, whose base demand failed, whose
    /// offset a rewind retired or whose serial is stale. It holds nothing in
    /// the engine, so nothing is released and no job is submitted; an
    /// unpublished batch made no offset valid. Any other failure is returned
    /// unchanged.
    pub async fn relinquish(self) -> Result<(), DirectoryFailure> {
        if !self.fenced() && self.base_demand().is_none() && !self.rewound() && !self.stale() {
            return Err(self);
        }
        Ok(())
    }
}
impl fmt::Debug for DirectoryFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectoryFailure")
            .field("reason", &self.reason)
            .field("provider", &self.provider)
            .field("mount", &self.stream.mount)
            .field("request", &self.stream.request)
            .field("serial", &self.stream.serial)
            .field("handle", &self.stream.handle)
            .field("offset", &self.stream.offset)
            .field("batch", &self.batch)
            .field("prefix", &self.prefix)
            .finish()
    }
}
impl fmt::Display for DirectoryFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.reason.fmt(f)
    }
}
impl std::error::Error for DirectoryFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.reason.as_ref())
    }
}
impl DirectoryStream {
    /// The request's first reading visit: an offset that no reply of this
    /// open handle handed out, one that a rewind retired, a closed handle
    /// and a stopped mount fail here.
    pub async fn prepare(
        services: Arc<dyn RequestServices>,
        mount: KernelMount,
        request: u64,
        serial: u64,
        handle: u64,
        read: KernelDirectoryRead,
    ) -> Result<Self, DirectoryFailure> {
        let mut stream = Self {
            services,
            mount,
            request,
            serial,
            handle,
            offset: read.offset,
            parent: None,
            window: None,
            attributes: read.attributes,
            names: read.names,
            ended: false,
        };
        match stream.visit(read.after).await {
            Ok(())
                if stream
                    .window
                    .as_ref()
                    .is_some_and(|window| window.rewound()) =>
            {
                Err(DirectoryFailure::new(Box::new(Rewound), stream, None))
            }
            Ok(()) => Ok(stream),
            Err(reason) => Err(DirectoryFailure::new(reason, stream, None)),
        }
    }
    /// The request's first reading visit on a descriptor this request
    /// opened, starting after `name` among the directory's names, whether or
    /// not `name` is still one of them: the NFS export resumes a client's
    /// listing at the name its cookie stands for when the descriptor that
    /// published that name was closed. No dot follows.
    ///
    /// The visit reads offset 2, so the reply it publishes is labelled as
    /// listed from the directory's first name, not after `name`: an offer
    /// takes its label from the offset's cursor (`offer_kernel_cookies`).
    /// Two things keep that label harmless, and a caller must keep both.
    /// No request reads offset 0 of such a descriptor, so the label never
    /// turns into a rewind (the NFS export opens a fresh descriptor for
    /// cookie 0; FUSE never calls this). A later request at offset 1 or 2
    /// of it reuses this reply only if its window begins with exactly this
    /// reply's names, which happens only when no current name sorts before
    /// them, where listing from the start and after `name` agree.
    pub async fn prepare_after(
        services: Arc<dyn RequestServices>,
        mount: KernelMount,
        request: u64,
        serial: u64,
        handle: u64,
        name: Vec<u8>,
        attributes: bool,
    ) -> Result<Self, DirectoryFailure> {
        let mut stream = Self {
            services,
            mount,
            request,
            serial,
            handle,
            offset: 2,
            parent: None,
            window: None,
            attributes,
            names: PAGE_ROWS,
            ended: false,
        };
        match stream.visit(Some(name)).await {
            Ok(()) => Ok(stream),
            Err(reason) => Err(DirectoryFailure::new(reason, stream, None)),
        }
    }
    async fn visit(&mut self, after: Option<Vec<u8>>) -> Result<(), ServiceError> {
        let started = std::time::Instant::now();
        let reply = self
            .services
            .directory_visit(
                self.mount,
                self.serial,
                self.handle,
                KernelDirectoryRead {
                    offset: self.offset,
                    after,
                    attributes: self.attributes,
                    names: self.names,
                },
            )
            .await;
        crate::requests::phase::charge(crate::requests::phase::Phase::DirectoryVisit, started);
        let reply = reply?;
        // The request's own value: the job and its receipt are gone before
        // any provider wait and before the publishing visit.
        let window = reply.into_owned();
        self.parent = self.parent.or(window.page.parent());
        self.window = Some(window);
        Ok(())
    }
    /// Fixed dot positions; no directory scan and no nlookup acquisition.
    pub fn dots(&self) -> impl Iterator<Item = (&'static str, u64, u64)> {
        let offset = self.offset;
        [
            Some((".", self.serial, 1)),
            self.parent.map(|parent| ("..", parent, 2)),
        ]
        .into_iter()
        .flatten()
        .filter(move |(_, _, cookie)| *cookie > offset)
    }
    /// Consume this state before another owner attempt. Empty whiteout windows
    /// keep advancing, yielding between windows, until an entry or real EOF.
    pub async fn next(mut self) -> Result<DirectoryStep, DirectoryFailure> {
        match self.advance().await {
            Ok(Some(batch)) => Ok(DirectoryStep::Batch(Box::new(DirectoryBatch {
                stream: self,
                batch,
            }))),
            Ok(None) => Ok(DirectoryStep::End(Box::new(self))),
            Err(reason) => Err(DirectoryFailure::new(reason, self, None)),
        }
    }
    async fn advance(&mut self) -> Result<Option<KernelDirectoryBatch>, ServiceError> {
        loop {
            let Some(window) = self.window.take().filter(|_| !self.ended) else {
                return Ok(None);
            };
            // Only a window whose inherited names, kinds or facts memory did
            // not hold takes one Store reader: a local directory, and a window
            // whose inherited entries are all resident, are answered without
            // it.
            let started = std::time::Instant::now();
            let base = if window.needs_base(self.attributes) {
                // One Store reader, admitted outside the owner job.
                Some(self.services.base().await?)
            } else {
                None
            };
            let batch = window.finish_with(base.as_ref(), self.attributes);
            drop(base); // Return the actual reader before another SQL job.
            crate::requests::phase::charge(crate::requests::phase::Phase::DirectoryFinish, started);
            let batch = match batch {
                Ok(batch) => batch,
                Err(error) => return Err(self.services.failed_base_read(error.into())),
            };
            // An empty cached directory still retires the positions from
            // its previous listing. Publish only when no later window can
            // contribute names to this reply.
            let empty_rewind = batch.continuation.is_none()
                && batch
                    .publish
                    .as_ref()
                    .is_some_and(|offer| offer.rewinds() && offer.directory().caches_listing());
            if !batch.entries.is_empty() || empty_rewind {
                return Ok(Some(batch));
            }
            match batch.continuation {
                Some(next) => {
                    // Every name of the window was removed: many more may be.
                    self.names = (2 * self.names).min(PAGE_ROWS);
                    self.visit(Some(next)).await?;
                }
                None => {
                    self.ended = true;
                    return Ok(None);
                }
            }
        }
    }
    pub fn retain(self, reason: ServiceError) -> DirectoryFailure {
        DirectoryFailure::new(reason, self, None)
    }
}
impl DirectoryBatch {
    pub fn entries(&self) -> impl Iterator<Item = (&KernelDirectoryEntry, u64)> {
        self.batch.entries.iter().zip(self.batch.first..)
    }
    /// A cold READDIRPLUS window whose accepted prefix needs a current
    /// overlay observation after its Store reader was returned.
    pub fn needs_attributes(&self) -> bool {
        !self.batch.attribute_candidates.is_empty()
    }
    pub async fn refresh_attributes(&mut self, prefix: usize) -> Result<(), ServiceError> {
        let Some(scope) = self.batch.attribute_scope.take() else {
            return Ok(());
        };
        let (positions, candidates): (Vec<_>, Vec<_>) = self
            .batch
            .attribute_candidates
            .drain(..)
            .take_while(|(index, _)| *index < prefix)
            .map(|(index, inherited_binding)| {
                let entry = &self.batch.entries[index];
                (
                    index,
                    KernelDirectoryAttributeCandidate {
                        name: entry.name.to_vec(),
                        serial: entry.serial,
                        inherited_binding,
                    },
                )
            })
            .unzip();
        if candidates.is_empty() {
            return Ok(());
        }
        let reply = self
            .stream
            .services
            .directory_attributes(scope, candidates)
            .await?;
        let rows = reply.get();
        if rows.len() != positions.len() {
            return Err(Box::new(OverlayError::Invalid("directory attribute reply")));
        }
        for (index, row) in positions.into_iter().zip(rows) {
            match row {
                KernelDirectoryAttribute::Local(inode) => {
                    self.batch.entries[index].stat = Some(ViewStat::from(inode.clone()));
                }
                KernelDirectoryAttribute::Unverified => self.batch.entries[index].stat = None,
                KernelDirectoryAttribute::Inherited => {}
            }
        }
        Ok(())
    }
    /// True when accepting `accepted` entries reaches the directory's end:
    /// the whole window was accepted and no name follows it. The reply then
    /// carries it as its own EOF, instead of spending a further request on an
    /// empty one.
    pub fn at_end(&self, accepted: usize) -> bool {
        accepted == self.batch.entries.len() && self.batch.exhausted
    }
    /// Whether this reply's offsets are published by this request. A reply
    /// that hands out handles takes their kernel references in that same
    /// publishing visit; a reused published reply takes none.
    pub fn publishes(&self) -> bool {
        self.batch.publish.is_some()
    }
    /// Records the entries whose handles this reply hands out, so the
    /// publishing visit takes their kernel references with the offsets.
    /// `accepted` is the prefix the reply buffer took; only published offsets
    /// can make a handle's fence answer, so a reused reply adopts nothing.
    pub fn adopt(&mut self, accepted: usize) {
        self.adopt_where(accepted, |entry| entry.stat.is_some());
    }
    fn adopt_where(&mut self, accepted: usize, eligible: impl Fn(&KernelDirectoryEntry) -> bool) {
        let Some(offer) = self.batch.publish.as_mut() else {
            return;
        };
        // Each handle's kind and name go with it: a directory's name is its
        // retained parent name, and any other's is recorded.
        let entries: Vec<(u64, bool, bool, Vec<u8>)> = self.batch.entries[..accepted]
            .iter()
            .filter(|entry| eligible(entry))
            .map(|entry| {
                let directory = entry.kind == InodeKind::Directory;
                let regular = entry.kind == InodeKind::RegularFile;
                (entry.serial, directory, regular, entry.name.to_vec())
            })
            .collect();
        offer.adopt(entries);
    }
    /// The facts of the directory this reply lists, for its `dir_attributes`.
    pub fn directory(&self) -> Option<&ViewStat> {
        self.batch.directory.as_ref()
    }
    /// Publish exactly the prefix that actually fit the kernel reply buffer,
    /// before the reply is sent. Offsets of an already published reply and
    /// an empty prefix publish nothing and submit no job, except that a
    /// rewinding offer is published with whatever prefix it has. Consuming
    /// self prevents a second attempt after an error or lost outcome.
    pub async fn accept(self, accepted: usize) -> Result<DirectoryStream, DirectoryFailure> {
        self.publish(accepted).await.map(|(stream, _)| stream)
    }
    /// Publish a prefix of a speculative READDIRPLUS reply. A reused offset
    /// grants no new lookup. Even a fresh one must still match the reading
    /// visit when it takes references. A false answer sends names alone.
    pub async fn accept_plus(
        mut self,
        accepted: usize,
    ) -> Result<(DirectoryStream, bool), DirectoryFailure> {
        if accepted <= self.batch.entries.len() {
            self.adopt_where(accepted, |entry| entry.speculative_stat().is_some());
            if let Some(offer) = &mut self.batch.publish {
                offer.require_current();
            }
        }
        self.publish(accepted).await
    }
    async fn publish(self, accepted: usize) -> Result<(DirectoryStream, bool), DirectoryFailure> {
        let Self {
            mut stream,
            mut batch,
        } = self;
        if accepted > batch.entries.len() {
            return Err(DirectoryFailure::new(
                Box::new(OverlayError::Invalid("kernel cookie prefix")),
                stream,
                Some(batch),
            )
            .with_prefix(accepted, false));
        }
        // One published window ends this reply even when names remain; the
        // next kernel read resumes after the last accepted offset.
        stream.ended = true;
        let Some(mut offer) = batch
            .publish
            .take()
            .filter(|offer| accepted != 0 || offer.rewinds())
        else {
            return Ok((stream, false));
        };
        if batch.exhausted && accepted == batch.entries.len() {
            offer.mark_exhausted();
        }
        let names = batch.entries[..accepted]
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        match stream.services.publish_cookies(offer, names).await {
            Ok(reply) => Ok((stream, *reply.get())),
            Err(reason) => {
                Err(DirectoryFailure::new(reason, stream, Some(batch)).with_prefix(accepted, true))
            }
        }
    }
    pub fn retain(self, reason: ServiceError) -> DirectoryFailure {
        DirectoryFailure::new(reason, self.stream, Some(self.batch))
    }
}
