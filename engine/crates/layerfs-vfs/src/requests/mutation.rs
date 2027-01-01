//! One kernel mutation: owner visits that record no request source, fact
//! reads between undecided visits, a single publishing visit, then the exact
//! post-reply release of its ticket.
use crate::ports::{
    mount::{BaseDemandFailed, Fenced, RequestServices, ServiceError, ServiceReply},
    wait::wait,
};
use crate::{
    JobOutcome, KernelMutationOutcome, KernelVisitRequest, Position, Refusal, Time, ViewStat,
    VisitFacts, WorkspaceError,
};
use layerfs_overlay::{KernelMount, OpenFile, Publication};
use std::{fmt, sync::Arc};

/// What the kernel asked for, before a handle's descriptor is resolved.
/// What a kernel mutation was asked to do, before its descriptor is known.
pub use crate::KernelInput as MutationInput;
#[derive(Clone, Debug)]
pub struct MutationRequest {
    pub mount: KernelMount,
    pub request: u64,
    /// The parent or target whose kernel reference admits this request.
    pub protected: u64,
    pub handle: Option<u64>,
    pub input: MutationInput,
    /// CREATE replies an open descriptor of this access mode with its entry.
    pub open: Option<bool>,
    /// Assigned at processing; the engine owns every stored time.
    pub now: Time,
}
/// A definite answer without filesystem publication or a ticket. Attempted
/// SQL and transient allocation observations remain counted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Declined {
    Refused(Refusal),
    /// Physical admission refused before BEGIN, or the atomic kernel job
    /// returned direct SQLite Full after known rollback and allocation
    /// observation. SQL/transient allocation work is paid; no filesystem
    /// mutation or publication ticket exists. Unknown outcomes stay retained.
    /// Or the serial allocator's Store was full: its write was rolled back,
    /// nothing was reserved.
    NoSpace,
    /// The serial allocator's writer was contended; nothing was reserved.
    Contended,
    /// A symlink target the kernel could not read back in one page.
    TargetTooLong,
}
/// The published result a reply is computed from, read from the deciding
/// job's own outcome. `changed` is false for a successful operation that had
/// nothing to publish.
#[derive(Debug)]
pub struct Published<'a> {
    pub stat: Option<ViewStat>,
    pub file: Option<OpenFile>,
    pub changed: bool,
    pub wcc: &'a [(Option<ViewStat>, Option<ViewStat>); 2],
    pub detached: Option<&'a ViewStat>,
    /// The inode a RENAME moved.
    pub moved: Option<&'a ViewStat>,
    /// The next install removes the addressed inode, which this mutation left
    /// as it was: one that changed it refuses that install.
    pub outgoing: bool,
}
pub(super) struct Custody {
    services: Arc<dyn RequestServices>,
    request: MutationRequest,
    // Retain the engine receipt through every consumer of the outcome.
    receipt: Option<ServiceReply<Arc<KernelMutationOutcome>>>,
    /// Published and not yet released: exactly one reply attempt is owed.
    publication: Option<Publication>,
}
/// A decided mutation. It still owns its publication ticket until the single
/// reply attempt has returned.
pub struct KernelMutation {
    /// The definite answer without a publication; otherwise the outcome in
    /// `custody` is the answer.
    declined: Option<Declined>,
    custody: Custody,
}
/// Exact failed step with the original request and every still-owned engine
/// reference. No destructor issues SQL, guesses whether a job ran, releases a
/// ticket or undoes a publication.
pub struct MutationFailure {
    pub reason: ServiceError,
    pub provider: Option<ServiceError>,
    custody: Custody,
}
/// An attempted owner job whose original result is not a usable answer.
#[derive(Debug)]
struct Attempted(Arc<KernelMutationOutcome>);
impl fmt::Display for Attempted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "attempted kernel mutation: {:?}", self.0.result)
    }
}
impl std::error::Error for Attempted {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.result.as_ref().err().map(|error| error as _)
    }
}
impl fmt::Debug for MutationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MutationFailure")
            .field("reason", &self.reason)
            .field("provider", &self.provider)
            .field("request", &self.custody.request)
            .field("publication", &self.custody.publication)
            .finish_non_exhaustive()
    }
}
impl fmt::Display for MutationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.reason.fmt(f)
    }
}
impl std::error::Error for MutationFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.reason.as_ref())
    }
}
impl MutationFailure {
    fn new(reason: ServiceError, custody: Custody) -> Self {
        let provider = match custody.services.provider_failure() {
            Ok(original) => original,
            Err(error) => Some(error),
        };
        Self {
            reason,
            provider,
            custody,
        }
    }
    pub fn request(&self) -> &MutationRequest {
        &self.custody.request
    }
    /// A ticket still owed its reply-attempt release. The mutation it covers
    /// is published and stays published.
    pub const fn publication(&self) -> Option<Publication> {
        self.custody.publication
    }
    pub fn outcome(&self) -> Option<&KernelMutationOutcome> {
        self.custody.outcome()
    }
    /// The mount's stopped fence refused the failed step before its attempt.
    pub fn fenced(&self) -> bool {
        self.reason.is::<Fenced>()
    }
    /// The failed step was a base demand of this request alone.
    pub fn base_demand(&self) -> Option<&BaseDemandFailed> {
        self.reason.downcast_ref()
    }
    /// Ends a mutation that was fenced or whose base demand failed. Both
    /// kinds of step precede the publishing visit, so it holds nothing and
    /// no job is issued; a failure that owes a ticket anyway, or that is of
    /// neither kind, is returned unchanged.
    pub fn relinquish(self) -> Result<(), MutationFailure> {
        if (!self.fenced() && self.base_demand().is_none()) || self.custody.publication.is_some() {
            return Err(self);
        }
        Ok(())
    }
}
impl KernelMutation {
    /// Drives one mutation to its deciding owner job. Need rounds publish
    /// nothing; the publishing job is the only attempt and is never replayed.
    pub fn perform(
        services: Arc<dyn RequestServices>,
        request: MutationRequest,
    ) -> Result<Self, MutationFailure> {
        let mut custody = Custody {
            services,
            request,
            receipt: None,
            publication: None,
        };
        match custody.decide() {
            Ok(declined) => Ok(Self { declined, custody }),
            Err(reason) => Err(MutationFailure::new(reason, custody)),
        }
    }
    pub fn value(&self) -> Result<Published<'_>, Declined> {
        if let Some(declined) = self.declined {
            return Err(declined);
        }
        let outcome = self.custody.outcome().expect("a decided mutation");
        let (inode, changed) = match &outcome.result {
            Ok(JobOutcome::Applied { inode, .. }) => (inode.clone(), true),
            Ok(JobOutcome::Unchanged { inode }) => (inode.clone(), false),
            _ => (None, false),
        };
        Ok(Published {
            stat: inode.map(Into::into),
            file: outcome.file.filter(|_| changed),
            changed,
            wcc: &outcome.wcc,
            detached: outcome.detached.as_ref(),
            moved: outcome.moved.as_ref(),
            outgoing: outcome.outgoing,
        })
    }
    /// Keeps a decided mutation whose reply could not be composed. Its ticket
    /// stays owned; the publication is not undone.
    pub fn retain(self, reason: ServiceError) -> MutationFailure {
        MutationFailure::new(reason, self.custody)
    }
    /// Called only after the single reply attempt returned. The publication
    /// ticket is released in one owner job, exactly once; a mutation that
    /// published nothing has nothing to release and issues no job. Kernel
    /// lookup and open owners persist independently.
    pub fn replied(mut self) -> Result<(), MutationFailure> {
        self.release_after_reply().map_err(|e| self.retain(e))
    }
    /// Borrow through the single release attempt so a caller isolating a
    /// panic still owns the mutation. On error or unwind retain it, never retry.
    pub fn release_after_reply(&mut self) -> Result<(), ServiceError> {
        self.custody.receipt = None;
        self.custody.release()
    }
}
impl Custody {
    fn outcome(&self) -> Option<&KernelMutationOutcome> {
        self.receipt.as_ref().map(|receipt| receipt.get().as_ref())
    }
    /// A mutation is served by owner visits that record no request source.
    /// A visit that publishes also takes the kernel custody of its reply; an
    /// undecided visit changed nothing, and the base facts it asked for are
    /// read here, outside the owner, before the next visit. The only thing
    /// left to release is the reply ticket of a publication. An answer that
    /// is not declined is the outcome kept in `receipt`.
    fn decide(&mut self) -> Result<Option<Declined>, ServiceError> {
        let MutationRequest {
            mount,
            request,
            protected,
            handle,
            open,
            now,
            ..
        } = self.request;
        let keep_handle = !matches!(self.request.input, MutationInput::Named(_))
            || matches!(
                (&self.request.input, open),
                (
                    MutationInput::Named(
                        crate::Operation::Unlink { .. }
                            | crate::Operation::Rmdir { .. }
                            | crate::Operation::Rename { .. }
                    ),
                    Some(false)
                )
            );
        let fresh = match &self.request.input {
            MutationInput::Named(operation) if operation.creates() => {
                match self.services.reserve_serial()? {
                    Ok(serial) => Some(serial),
                    Err(declined) => return Ok(Some(declined)),
                }
            }
            _ => None,
        };
        self.recognize()?;
        let mut facts = Arc::new(VisitFacts::default());
        loop {
            let visit = KernelVisitRequest {
                mount,
                request,
                serial: protected,
                handle: handle.filter(|_| keep_handle),
                input: self.request.input.clone(),
                open,
                now,
                fresh,
                facts: facts.clone(),
            };
            let started = std::time::Instant::now();
            let receipt = wait(self.services.mutate_visit(visit));
            crate::requests::phase::charge(crate::requests::phase::Phase::MutateVisit, started);
            self.receipt = Some(receipt?);
            let original = self.receipt.as_ref().unwrap().get().clone();
            let needs = match &original.result {
                Ok(JobOutcome::Applied { publication, .. }) => {
                    self.publication = Some(*publication);
                    return Ok(None);
                }
                Ok(JobOutcome::Unchanged { .. }) => return Ok(None),
                Ok(JobOutcome::Refused(refusal)) => return Ok(Some(Declined::Refused(*refusal))),
                Ok(JobOutcome::Needs(needs)) if !needs.is_empty() => needs,
                // Only the atomic visit's direct, known rollback qualifies.
                // Keep its original completion until the one ENOSPC reply and
                // normal release. Uncertain wrappers/provider ambiguity remain
                // attempted failures with their original custody.
                Err(WorkspaceError::Overlay(error))
                    if error.is_no_space()
                        && self.publication.is_none()
                        && self
                            .services
                            .provider_failure()
                            .is_ok_and(|failure| failure.is_none()) =>
                {
                    return Ok(Some(Declined::NoSpace))
                }
                _ => return Err(Box::new(Attempted(original))),
            };
            self.receipt = None;
            // One Store reader, admitted outside the owner job.
            let started = std::time::Instant::now();
            let base = wait(self.services.base())?;
            let path = match &self.request.input {
                MutationInput::Named(operation) => operation.destination_path(),
                _ => None,
            };
            let result = Arc::make_mut(&mut facts).supply(&base, needs, path);
            drop(base); // Return the actual reader before another SQL wait.
            crate::requests::phase::charge(crate::requests::phase::Phase::MutateSupply, started);
            if let Err(error) = result {
                return Err(self.services.failed_base_read(error.into()));
            }
        }
    }
    /// What a write's own bytes say about committed content is settled once,
    /// before the first owner visit that sees them, and is part of every such
    /// visit. An appending write's offset is decided in the job, and the job
    /// keeps no claims for it, so it is not examined.
    fn recognize(&mut self) -> Result<(), ServiceError> {
        if let MutationInput::Write {
            position: Position::At(offset),
            data,
            cached: false,
        } = &mut self.request.input
        {
            let protected = self.request.protected;
            *data = wait(self.services.recognize(protected, *offset, data.clone()))?;
        }
        Ok(())
    }
    fn release(&mut self) -> Result<(), ServiceError> {
        if let Some(publication) = self.publication {
            let started = std::time::Instant::now();
            let released = wait(self.services.reply_attempted(publication));
            crate::requests::phase::charge(crate::requests::phase::Phase::MutateRelease, started);
            drop(released?);
            self.publication = None;
        }
        Ok(())
    }
}
