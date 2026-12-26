//! A kernel request served by visits that record no request source. Eligible
//! untouched visits use a concurrent view; other visits are one exclusive job
//! over current rows. Nothing is left to release after either path. Base
//! facts a visit needs are read from objects already resident in the
//! canonical cache, inside the visit. A fact that is not resident leaves the
//! visit undecided and unchanged: the caller reads it outside the owner,
//! tagged with its base root, and visits again. A later visit uses facts only
//! of the base the Workspace has at that moment, so an install between two
//! visits costs another read and never a stale answer.
use crate::job::run::Decided;
use crate::operations::kernel::lookup::decide_read;
use crate::operations::kernel::mutation::effect;
use crate::{
    BaseFacts, BaseView, JobOutcome, KernelMutationOutcome, KernelReadDecision,
    KernelReadOperation, KernelReadOutcome, NamespaceJob, Need, Operation, Position, Refusal, Time,
    ViewStat, VisitFacts, Workspace, WorkspaceError, WorkspaceResult, WriteData,
};
use layerfs_content::{
    filesystem::{name::identity::MAXIMUM_INODE_SERIAL, PathName},
    ContentError,
};
use layerfs_overlay::{
    BaseSource, Binding, KernelMount, OpenFile, Overlay, OverlayError, SourceRows,
};
use std::{borrow::Cow, fmt, sync::Arc};

/// Fact rounds one visit may take from resident objects. A window of one job,
/// not a limit of any operation: an undecided visit continues elsewhere.
const ROUNDS: usize = 4;

/// What a kernel mutation was asked to do, before its descriptor is known.
#[derive(Clone, Debug)]
pub enum KernelInput {
    Named(Operation),
    /// `Position::End` is an `O_APPEND` write: its bytes land at the file's
    /// end as the job finds it, not where the kernel's cached size put them.
    /// A `cached` (mapped) store always names its offset.
    Write {
        position: Position,
        data: WriteData,
        cached: bool,
    },
    Attributes {
        mode: Option<u32>,
        mtime: Option<Time>,
        size: Option<u64>,
    },
}
impl KernelInput {
    /// The operation over the request's descriptor, when the two agree.
    pub fn operation(&self, file: Option<OpenFile>) -> Option<Operation> {
        Some(match (self, file) {
            (Self::Named(operation), None) => operation.clone(),
            (
                Self::Write {
                    position,
                    data,
                    cached,
                },
                Some(file),
            ) => match (cached, position) {
                (true, Position::At(offset)) => Operation::StoreOpen {
                    file,
                    offset: *offset,
                    data: data.clone(),
                },
                (true, Position::End) => return None,
                (false, position) => Operation::WriteOpen {
                    file,
                    position: *position,
                    data: data.clone(),
                },
            },
            (Self::Attributes { mode, mtime, size }, Some(file)) => Operation::SetOpenAttributes {
                file,
                mode: *mode,
                mtime: *mtime,
                size: *size,
            },
            _ => return None,
        })
    }
    fn creates(&self) -> bool {
        matches!(self, Self::Named(operation) if operation.creates())
    }
}
/// One kernel mutation request as its callback received it.
#[derive(Clone, Debug)]
pub struct KernelVisitRequest {
    pub mount: KernelMount,
    pub request: u64,
    /// The inode the kernel holds for this request: a parent or the target.
    pub serial: u64,
    /// The descriptor of a handle-addressed mutation.
    pub handle: Option<u64>,
    pub input: KernelInput,
    pub open: Option<bool>,
    pub now: Time,
    /// The reserved serial of a creating operation.
    pub fresh: Option<u64>,
    /// Base facts read for earlier undecided visits of this request.
    pub facts: Arc<VisitFacts>,
}
/// LOOKUP, GETATTR, OPEN of a regular file or OPENDIR as one owner job.
#[derive(Clone)]
pub struct KernelReadVisit {
    mount: KernelMount,
    serial: u64,
    handle: Option<u64>,
    operation: KernelReadOperation,
    /// The kernel request an OPEN's or OPENDIR's descriptor is recorded for.
    open: Option<u64>,
    facts: Arc<VisitFacts>,
    resident: BaseView,
}
/// One kernel mutation as one owner job.
#[derive(Clone)]
pub struct KernelMutationVisit {
    request: KernelVisitRequest,
    root: u64,
    resident: BaseView,
}
impl fmt::Debug for KernelReadVisit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KernelReadVisit")
            .field("mount", &self.mount)
            .field("serial", &self.serial)
            .field("handle", &self.handle)
            .field("operation", &self.operation)
            .finish_non_exhaustive()
    }
}
impl fmt::Debug for KernelMutationVisit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KernelMutationVisit")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}
/// The request's facts of the visit's own base, or none.
fn carried(facts: &VisitFacts, source: BaseSource) -> Cow<'_, BaseFacts> {
    match facts.of(source.root()) {
        Some(facts) => Cow::Borrowed(facts),
        None => Cow::Owned(BaseFacts::default()),
    }
}
/// Supplies what one evaluation asked for from resident objects of the
/// visit's own base. False leaves the decision as it was.
fn supply(
    resident: &BaseView,
    source: BaseSource,
    facts: &mut BaseFacts,
    needs: &[Need],
    path: Option<&[PathName]>,
) -> bool {
    resident.identity().0.to_bytes() == source.root() && resident.supply(facts, needs, path).is_ok()
}
impl Workspace {
    /// `resident` reads canonical objects from memory only. No I/O here.
    pub fn kernel_read_visit(
        &self,
        resident: Arc<crate::CanonicalClient>,
        mount: KernelMount,
        serial: u64,
        handle: Option<u64>,
        operation: KernelReadOperation,
        facts: Arc<VisitFacts>,
    ) -> WorkspaceResult<KernelReadVisit> {
        let base = self.base()?;
        if mount.engine() != self.route().engine()
            || mount.root_serial() != base.root().root_inode().serial()
        {
            return Err(OverlayError::Stale.into());
        }
        if !matches!(
            operation,
            KernelReadOperation::Lookup { .. }
                | KernelReadOperation::Getattr { .. }
                | KernelReadOperation::ReacquireLeaf { .. }
        ) {
            return Err(ContentError::InvalidRecord("kernel visit operation").into());
        }
        Ok(KernelReadVisit {
            mount,
            serial,
            handle,
            operation,
            open: None,
            facts,
            resident: base.with_client(resident),
        })
    }
    /// OPEN of the regular file `serial`, which the kernel references, for
    /// the kernel request `request`. `resident` reads from memory only.
    pub fn kernel_open_visit(
        &self,
        resident: Arc<crate::CanonicalClient>,
        mount: KernelMount,
        request: u64,
        serial: u64,
        writable: bool,
        facts: Arc<VisitFacts>,
    ) -> WorkspaceResult<KernelReadVisit> {
        let operation = KernelReadOperation::Open { serial, writable };
        self.opening_visit(resident, mount, request, serial, operation, facts)
    }
    /// OPENDIR of the directory `serial`, which the kernel references, for
    /// the kernel request `request`. `resident` reads from memory only.
    pub fn kernel_opendir_visit(
        &self,
        resident: Arc<crate::CanonicalClient>,
        mount: KernelMount,
        request: u64,
        serial: u64,
        facts: Arc<VisitFacts>,
    ) -> WorkspaceResult<KernelReadVisit> {
        let operation = KernelReadOperation::Opendir { serial };
        self.opening_visit(resident, mount, request, serial, operation, facts)
    }
    fn opening_visit(
        &self,
        resident: Arc<crate::CanonicalClient>,
        mount: KernelMount,
        request: u64,
        serial: u64,
        operation: KernelReadOperation,
        facts: Arc<VisitFacts>,
    ) -> WorkspaceResult<KernelReadVisit> {
        let base = self.base()?;
        if mount.engine() != self.route().engine()
            || mount.root_serial() != base.root().root_inode().serial()
        {
            return Err(OverlayError::Stale.into());
        }
        Ok(KernelReadVisit {
            mount,
            serial,
            handle: None,
            operation,
            open: Some(request),
            facts,
            resident: base.with_client(resident),
        })
    }
    pub fn kernel_mutation_visit(
        &self,
        resident: Arc<crate::CanonicalClient>,
        request: KernelVisitRequest,
    ) -> WorkspaceResult<KernelMutationVisit> {
        let base = self.base()?;
        let root = base.root().root_inode().serial();
        if request.mount.engine() != self.route().engine() || request.mount.root_serial() != root {
            return Err(OverlayError::Stale.into());
        }
        if request.input.creates() != request.fresh.is_some()
            || request
                .fresh
                .is_some_and(|serial| serial == 0 || serial > MAXIMUM_INODE_SERIAL)
        {
            return Err(ContentError::InvalidRecord("mutation reserved serial").into());
        }
        Ok(KernelMutationVisit {
            request,
            root,
            resident: base.with_client(resident),
        })
    }
}
impl KernelReadVisit {
    pub const fn mount(&self) -> KernelMount {
        self.mount
    }

    /// The answer, a refusal or the needs of an undecided visit. An
    /// undecided visit has written nothing. A decided OPEN or OPENDIR
    /// carries its descriptor as the observation's open or directory
    /// candidate.
    pub fn perform(&self, db: &Overlay) -> KernelReadOutcome {
        if let KernelReadOperation::ReacquireLeaf { serial } = self.operation {
            let recovered = if serial != self.serial || self.handle.is_some() {
                Err(OverlayError::Invalid("kernel leaf lookup identity"))
            } else {
                db.reacquire_kernel_leaf(self.mount, serial, |root| {
                    self.facts
                        .of(root)
                        .and_then(|facts| facts.live_leaf(serial))
                        .or_else(|| {
                            if self.resident.identity().0.to_bytes() != root {
                                return None;
                            }
                            self.resident.live_leaf(serial).ok()
                        })
                })
            };
            let (decision, result) = match recovered {
                Ok(Some(owner)) => (Some(KernelReadDecision::Reacquired(owner)), Ok(None)),
                Ok(None) => (
                    Some(KernelReadDecision::Needs(vec![Need::LiveLeaf(serial)])),
                    Ok(None),
                ),
                Err(error) => (None, Err(error)),
            };
            return KernelReadOutcome {
                decision,
                result,
                open_candidate: None,
                directory_candidate: None,
            };
        }
        let lookup = match &self.operation {
            KernelReadOperation::Lookup { name, .. } => Some(name.as_bytes()),
            _ => None,
        };
        let none = BaseFacts::default();
        let decide = |rows: SourceRows<'_>, source: BaseSource| {
            let facts = self.facts.of(source.root()).unwrap_or(&none);
            let own = self.resident.identity().0.to_bytes() == source.root();
            let resident = own.then_some(&self.resident);
            decide_read(
                &self.operation,
                facts,
                resident,
                self.mount,
                rows,
                self.serial,
            )
        };
        match (&self.operation, self.open) {
            (KernelReadOperation::Open { writable, .. }, Some(request)) => {
                db.open_kernel_visit(self.mount, request, self.serial, *writable, decide)
            }
            (KernelReadOperation::Opendir { .. }, Some(request)) => {
                db.opendir_kernel_visit(self.mount, request, self.serial, decide)
            }
            _ => db.observe_kernel_visit(self.mount, self.serial, self.handle, lookup, decide),
        }
    }

    /// Concurrent fast path for untouched base LOOKUP, GETATTR, and OPEN.
    /// Returns `None` without mutating state whenever exclusive handling is needed.
    pub fn try_perform_concurrent(
        &self,
        view: &layerfs_overlay::ConcurrentView,
    ) -> Option<KernelReadOutcome> {
        if matches!(
            self.operation,
            KernelReadOperation::ReacquireLeaf { .. } | KernelReadOperation::Opendir { .. }
        ) {
            return None;
        }
        let lookup = match &self.operation {
            KernelReadOperation::Lookup { name, .. } => Some(name.as_bytes()),
            _ => None,
        };
        let none = BaseFacts::default();
        let decide = |rows: SourceRows<'_>, source: BaseSource| {
            let facts = self.facts.of(source.root()).unwrap_or(&none);
            let own = self.resident.identity().0.to_bytes() == source.root();
            let resident = own.then_some(&self.resident);
            decide_read(
                &self.operation,
                facts,
                resident,
                self.mount,
                rows,
                self.serial,
            )
        };
        let outcome = match (&self.operation, self.open) {
            (KernelReadOperation::Open { writable, .. }, Some(request)) => {
                view.try_open_kernel_visit(self.mount, request, self.serial, *writable, decide)
            }
            _ => {
                view.try_observe_kernel_visit(self.mount, self.serial, self.handle, lookup, decide)
            }
        };
        let outcome = outcome?;
        // The concurrent evaluator intentionally sees no Overlay rows. If a
        // LOOKUP misses its empty source rows and asks for a touched inode,
        // the exclusive evaluator can answer from the local row directly;
        // acquiring a base reader here would only make an unused Store read.
        if matches!(&self.operation, KernelReadOperation::Lookup { .. })
            && matches!(
                &outcome.decision,
                Some(KernelReadDecision::Needs(needs))
                    if needs.iter().any(|need| matches!(
                        need,
                        Need::Inode(serial) if view.inode_is_touched(*serial)
                    ))
            )
        {
            return None;
        }
        Some(outcome)
    }
}
impl KernelMutationVisit {
    pub const fn mount(&self) -> KernelMount {
        self.request.mount
    }

    /// The applied outcome, a definite answer without effect, or the needs
    /// of an undecided visit. An undecided visit has written nothing.
    pub fn perform(&self, db: &Overlay) -> KernelMutationOutcome {
        let KernelVisitRequest {
            mount,
            request,
            serial,
            handle,
            open,
            now,
            fresh,
            ..
        } = self.request;
        let detached_handle = handle.filter(|_| {
            open == Some(false)
                && matches!(
                    self.request.input,
                    KernelInput::Named(
                        Operation::Unlink { .. }
                            | Operation::Rmdir { .. }
                            | Operation::Rename { .. }
                    )
                )
        });
        let handle = handle.filter(|_| detached_handle.is_none());
        let mut decided = None;
        let mut published = None;
        let mut wcc: [(Option<ViewStat>, Option<ViewStat>); 2] = Default::default();
        let mut detached = None;
        let mut moved = None;
        let before_stat = |rows: SourceRows<'_>, facts: &BaseFacts, target: u64| {
            rows.inode(target)
                .ok()
                .flatten()
                .or_else(|| facts.inode(target).and_then(Clone::clone))
                .map(ViewStat::from)
        };
        let after_stat = |changes: &layerfs_overlay::Changes, target: u64| {
            changes
                .inodes
                .iter()
                .find(|inode| inode.serial == target)
                .cloned()
                .map(ViewStat::from)
        };
        let applied = db.mutate_kernel_visit(mount, request, serial, handle, |rows, file| {
            let source = rows.source();
            let Some(operation) = self.request.input.operation(file) else {
                decided = Some(Ok(JobOutcome::Refused(Refusal::Invalid)));
                return Ok(None);
            };
            let mut job = NamespaceJob {
                source,
                root: self.root,
                operation,
                now,
                serial: fresh,
                facts: carried(&self.request.facts, source).into_owned(),
            };
            let mut round = 0;
            loop {
                match job.decide_visit(db, rows, mount) {
                    Ok(Decided::Final(JobOutcome::Needs(needs)))
                        if round < ROUNDS
                            && supply(
                                &self.resident,
                                source,
                                &mut job.facts,
                                &needs,
                                job.operation.destination_path(),
                            ) =>
                    {
                        round += 1;
                    }
                    Ok(Decided::Final(outcome)) => {
                        if let JobOutcome::Unchanged { ref inode } = outcome {
                            if let Operation::Rename {
                                parent, new_parent, ..
                            } = &job.operation
                            {
                                let from = before_stat(rows, &job.facts, *parent);
                                wcc[0] = (from.clone(), from);
                                wcc[1] = if new_parent == parent {
                                    wcc[0].clone()
                                } else {
                                    let to = before_stat(rows, &job.facts, *new_parent);
                                    (to.clone(), to)
                                };
                            } else {
                                let stat = inode
                                    .clone()
                                    .map(ViewStat::from)
                                    .or_else(|| before_stat(rows, &job.facts, serial));
                                wcc[0] = (stat.clone(), stat);
                            }
                        }
                        decided = Some(Ok(outcome));
                        return Ok(None);
                    }
                    Ok(Decided::Publish { changes, inode }) => {
                        if let Operation::Rename {
                            parent,
                            new_parent,
                            new_name,
                            ..
                        } = &job.operation
                        {
                            wcc[0] = (
                                before_stat(rows, &job.facts, *parent),
                                after_stat(&changes, *parent),
                            );
                            wcc[1] = if new_parent == parent {
                                wcc[0].clone()
                            } else {
                                (
                                    before_stat(rows, &job.facts, *new_parent),
                                    after_stat(&changes, *new_parent),
                                )
                            };
                            // The moved inode keeps its row and attributes: the
                            // destination binding this job wrote names it.
                            moved = changes
                                .directory_entries
                                .iter()
                                .find(|change| {
                                    change.parent == *new_parent
                                        && change.name == new_name.as_bytes()
                                })
                                .and_then(|change| match &change.binding {
                                    Binding::Bound { serial, .. } => {
                                        before_stat(rows, &job.facts, *serial)
                                    }
                                    Binding::Removed { .. } => None,
                                });
                            let dirs = if new_parent == parent { 1 } else { 2 };
                            if changes.inodes.len() > dirs {
                                detached = changes.inodes.last().cloned().map(ViewStat::from);
                            }
                        } else {
                            wcc[0] = (
                                before_stat(rows, &job.facts, serial),
                                after_stat(&changes, serial),
                            );
                            if matches!(
                                job.operation,
                                Operation::Unlink { .. } | Operation::Rmdir { .. }
                            ) {
                                detached = changes.inodes.first().cloned().map(ViewStat::from);
                            }
                        }
                        let effect = effect(&job.operation, job.serial, open);
                        db.prepare_kernel_mutation(
                            mount,
                            request.to_be_bytes(),
                            &changes,
                            effect,
                            open == Some(false),
                            detached_handle,
                        )?;
                        published = Some(inode);
                        return Ok(Some((*changes, effect)));
                    }
                    Err(WorkspaceError::Overlay(error)) => return Err(error),
                    Err(error) => {
                        decided = Some(Err(error));
                        return Ok(None);
                    }
                }
            }
        });
        let mut file = None;
        let result = match (applied, decided, published) {
            (Err(error), _, _) => Err(error.into()),
            (Ok(Some(applied)), _, Some(inode)) => {
                file = applied.file;
                Ok(JobOutcome::Applied {
                    publication: applied.publication,
                    inode,
                })
            }
            (Ok(None), Some(decided), _) => decided,
            _ => Err(ContentError::InvalidRecord("undecided kernel visit").into()),
        };
        KernelMutationOutcome {
            result,
            file,
            wcc,
            detached,
            moved,
        }
    }
}
