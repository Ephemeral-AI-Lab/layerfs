//! Consuming exact captured preparation; original custody never releases on Drop.
use super::{
    context, normalize,
    source::{Complete, Input},
    state::{Shared, State},
};
use crate::construction::outcome::nanos;
use crate::{
    BaseView, ConstructionBackingCustody, NoteRecords, OverlayCapturedRuns,
    OverlayOperationRecords, Workspace, WorkspaceError,
};
use layerfs_content::{
    apply_indexed_edits_view, construct_next_whole, construct_runs,
    construct_runs_with_predecessor,
    filesystem::{InodeIdentity, InodeScope},
    ConstructedFile, ConstructionCapacities, ConstructionPolicy, ContentError, ContentResult,
    FileContent, FileView, FinalizedConsumer, IndexedEditRequest, ObjectId, PredecessorBase,
};
use layerfs_overlay::{
    CapturedReader, IndexedOperationRecordScope, Inode, InodeKind, OverlayError,
};
use layerfs_telemetry::timer::TimingScope;
use std::{fmt, time::Instant};

/// Actual adapter visits only; not whole-operation I/O, copies or residency.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CapturedFileWork {
    /// Actual captured-run calls made while preparing final changes.
    pub normalization_steps: u64,
    /// Actual captured-run calls made by the construction/comparison source.
    pub source_steps: u64,
    /// Rows from successful returned units; failed original SQL work remains
    /// in its retained provider Completion and is not declared zero here.
    pub metadata_rows: u64,
    /// Stale rows from successful returned units, with the same scope.
    pub stale_rows: u64,
    /// Exact number of sealed normalized records.
    pub normalized_edits: u64,
    /// Planned compare-to-construction backwards restarts, never failed replay.
    pub source_resets: u64,
    /// Successfully retained immutable file classifications; failed opens are
    /// represented by their original cause rather than counted as success.
    pub classifications: u64,
    /// Bytes of references and inherited ranges read from committed content:
    /// those the edit script could not retain, offered as new bytes, and all
    /// of a file that is built whole.
    pub committed_bytes: u64,
    /// Successful bounded windows authenticating a shifted edit edge.
    pub edge_windows: u64,
    /// Logical bytes acquired for edge comparison, counting both sources.
    /// These are not physical IO or whole-operation read counts.
    pub edge_read_bytes: u64,
    /// Bytes whose unchanged base mapping survived authenticated edge trimming.
    pub edge_retained_bytes: u64,
    /// Nanoseconds binding the file (captured inode and base file lookups)
    /// and reading its runs (payload and committed bytes). Observations only.
    pub bind_ns: u64,
    pub source_ns: u64,
    /// Nanoseconds the consumer spent on a whole file outside its reads, after
    /// each run and after the last: chunking, hashing, mapping and accepting
    /// it. Raw wall, an observation only; a changed base file built from
    /// indexed edits reads no whole-file runs and reports zero.
    pub chunk_ns: u64,
}
/// Exact retained reader, record scope and first-original errors for caller fences.
/// This value and its Drop perform no reader/operation release or retry.
pub struct CapturedFileCustody {
    pub reader: CapturedReader,
    pub serial: u64,
    /// Retains the operation's authorized client, including original port failures.
    pub base: Option<BaseView>,
    pub file: Option<FileView>,
    pub records: ConstructionBackingCustody,
    /// First adapter/content cause; record failures remain in records.failure.
    pub failure: Option<WorkspaceError>,
    pub work: CapturedFileWork,
}
/// One construction result and all original local custody, including on failure.
pub struct CapturedFileAttempt {
    pub result: ContentResult<ConstructedFile>,
    pub custody: CapturedFileCustody,
}
impl fmt::Debug for CapturedFileCustody {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("CapturedFileCustody")
            .field("reader", &self.reader)
            .field("serial", &self.serial)
            .field("base", &self.base.as_ref().map(BaseView::identity))
            .field("file", &self.file.as_ref().map(FileView::root))
            .field("records", &self.records)
            .field("failure", &self.failure)
            .field("work", &self.work)
            .finish()
    }
}
/// The file a fresh one replaces, offered as its delta base.
#[derive(Clone, Copy)]
pub(crate) enum Predecessor {
    /// A base serial, resolved by the file's own construction.
    Serial(Option<u64>),
    /// The content root of a base regular file, resolved with its page's
    /// ([`BaseView::earlier`](crate::BaseView)); `None` offers nothing.
    Root(Option<ObjectId>),
}
impl Predecessor {
    /// The content root to offer: a serial the base does not hold, or holds as
    /// another kind, is no candidate; any other failure is the base's own.
    pub fn root(self, base: &BaseView) -> Result<Option<ObjectId>, WorkspaceError> {
        let serial = match self {
            Self::Root(root) => return Ok(root),
            Self::Serial(None) => return Ok(None),
            Self::Serial(Some(serial)) => serial,
        };
        match base.captured_file(serial) {
            Ok(file) => Ok(file.map(|file| file.view.root())),
            Err(WorkspaceError::Content(ContentError::WrongLogicalRole)) => Ok(None),
            Err(original) => Err(original),
        }
    }
}
/// What the page of a file has of it: its binding does not ask for that again.
#[derive(Clone, Copy, Default)]
pub(crate) struct Paged<'p> {
    /// Its captured row.
    pub inode: Option<&'p Inode>,
    /// The page's base files, asked for in one demand (#810 F5): the base
    /// file's length comes from there, and its content root was fetched with
    /// the window's.
    pub window: Option<&'p crate::base::BaseFiles>,
    /// A file shorter than this whose base version is stored whole is built
    /// from its complete runs.
    pub whole_below: u64,
}
#[derive(Clone, Copy)]
pub(super) struct Facts {
    pub reader: CapturedReader,
    pub records_scope: IndexedOperationRecordScope,
    pub serial: u64,
    pub scope: InodeScope,
    pub profile: ObjectId,
    pub file_root: Option<ObjectId>,
    pub base_size: u64,
    pub final_size: u64,
}
/// One sealed final-state plan over exact captured input and indexed records.
/// Consuming construct prevents recovery of a failed attempt as another plan.
pub struct CapturedFileEdits<'a, P: OverlayCapturedRuns + OverlayOperationRecords + ?Sized> {
    provider: &'a P,
    shared: Shared<'a, P>,
    base: Option<BaseView>,
    file: Option<FileView>,
    reader: CapturedReader,
    serial: u64,
    facts: Option<Facts>,
    count: usize,
    context: Vec<u8>,
    /// Whether the file is built from its complete runs, with no edit plan.
    whole: bool,
}
impl<'a, P: OverlayCapturedRuns + OverlayOperationRecords + ?Sized> CapturedFileEdits<'a, P> {
    /// Derives every root/kind/length from this Workspace's operation provider,
    /// exact retained reader and captured point; callers select only the serial
    /// and actual record owner/scope. Failed preparation returns original custody.
    // Keep already-owned failure/input custody inline: reporting admission
    // failure must not first allocate a second error envelope.
    #[allow(clippy::result_large_err)]
    pub fn prepare(
        workspace: &Workspace,
        provider: &'a P,
        reader: CapturedReader,
        serial: u64,
        records_scope: IndexedOperationRecordScope,
        notes: Box<dyn layerfs_content::IndexedEditBacking>,
    ) -> Result<Self, CapturedFileCustody> {
        let paged = Paged::default();
        Self::prepare_in(
            workspace,
            provider,
            reader,
            serial,
            records_scope,
            notes,
            paged,
        )
    }
    /// [`Self::prepare`] with what the page of the file has of it.
    ///
    /// A file shorter than `paged.whole_below` whose committed version is
    /// stored whole gets no plan. Its next version is one object with every
    /// byte of it, so its complete runs are read once, over the version already
    /// held, instead of once for the plan, once to compare and once to build.
    /// The root is the same either way.
    #[allow(clippy::result_large_err, clippy::too_many_arguments)]
    pub(crate) fn prepare_in(
        workspace: &Workspace,
        provider: &'a P,
        reader: CapturedReader,
        serial: u64,
        records_scope: IndexedOperationRecordScope,
        notes: Box<dyn layerfs_content::IndexedEditBacking>,
        paged: Paged<'_>,
    ) -> Result<Self, CapturedFileCustody> {
        let mut owner = Self {
            provider,
            shared: Shared::new(State {
                records: NoteRecords::new(notes, records_scope),
                marker: std::marker::PhantomData,
                failure: None,
                work: CapturedFileWork::default(),
                window: Default::default(),
            }),
            base: None,
            file: None,
            reader,
            serial,
            facts: None,
            count: 0,
            context: Vec::new(),
            whole: false,
        };
        let result = owner
            .bind(workspace, records_scope, paged)
            .and_then(|facts| {
                owner.facts = Some(facts);
                let stored = owner.file.as_ref().map(FileView::content);
                owner.whole = (1..paged.whole_below).contains(&facts.final_size)
                    && matches!(stored, Some(FileContent::WholeFile { .. }));
                if owner.whole {
                    return Ok((0, Vec::new()));
                }
                normalize::prepare(
                    provider,
                    &owner.shared,
                    facts,
                    owner.base.as_ref(),
                    owner.file.as_ref(),
                )
                .map_err(WorkspaceError::Content)
            });
        match result {
            Ok((count, context)) => {
                owner.count = count;
                owner.context = context;
                Ok(owner)
            }
            Err(original) => {
                owner.shared.borrow_mut().original(original);
                Err(owner.into_custody())
            }
        }
    }
    /// A file the immutable base does not hold, constructed straight from its
    /// captured runs with no normalized-edit records. The binding is the one
    /// `prepare` makes, and it must find no base file. A base-less file's
    /// only edit is one insert of its whole final length, and the run
    /// construction never reads that edit, so no edit or context record is
    /// written, read or reclaimed. The caller's attempt guards that each
    /// serial is constructed once. Failed binding or construction returns the
    /// original custody, as `construct` does.
    ///
    /// `predecessor` is the file a rename put this one in place of (#352
    /// F-063), or the file the base held at its path (#88). When the base
    /// holds it as a regular file, its chunks are offered as the new chunks'
    /// delta bases, or its root as a whole-file result's; a predecessor the
    /// base no longer holds, or holds as another kind, offers nothing.
    #[allow(clippy::too_many_arguments)]
    pub fn construct_new(
        workspace: &Workspace,
        provider: &'a P,
        reader: CapturedReader,
        serial: u64,
        records_scope: IndexedOperationRecordScope,
        notes: Box<dyn layerfs_content::IndexedEditBacking>,
        predecessor: Option<u64>,
        policy: ConstructionPolicy,
        capacities: &ConstructionCapacities,
        consumer: &mut dyn FinalizedConsumer,
        scope: TimingScope<'_>,
    ) -> CapturedFileAttempt {
        Self::construct_replacing(
            workspace,
            provider,
            reader,
            serial,
            records_scope,
            notes,
            None,
            Predecessor::Serial(predecessor),
            policy,
            capacities,
            consumer,
            scope,
        )
    }
    /// [`Self::construct_new`] with the file's captured row, when its page has
    /// it, over a predecessor its caller may have resolved with its page's
    /// others.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn construct_replacing(
        workspace: &Workspace,
        provider: &'a P,
        reader: CapturedReader,
        serial: u64,
        records_scope: IndexedOperationRecordScope,
        notes: Box<dyn layerfs_content::IndexedEditBacking>,
        inode: Option<&Inode>,
        predecessor: Predecessor,
        policy: ConstructionPolicy,
        capacities: &ConstructionCapacities,
        consumer: &mut dyn FinalizedConsumer,
        scope: TimingScope<'_>,
    ) -> CapturedFileAttempt {
        let mut owner = Self {
            provider,
            shared: Shared::new(State {
                records: NoteRecords::new(notes, records_scope),
                marker: std::marker::PhantomData,
                failure: None,
                work: CapturedFileWork::default(),
                window: Default::default(),
            }),
            base: None,
            file: None,
            reader,
            serial,
            facts: None,
            count: 0,
            context: Vec::new(),
            whole: false,
        };
        let bound = owner
            .bind(
                workspace,
                records_scope,
                Paged {
                    inode,
                    ..Paged::default()
                },
            )
            .and_then(|facts| {
                if facts.file_root.is_some() {
                    return Err(ContentError::InvalidRecord("captured new file has a base").into());
                }
                Ok(facts)
            });
        let result = match bound {
            Ok(facts) => {
                owner.facts = Some(facts);
                owner.run_new(predecessor, policy, capacities, consumer, scope)
            }
            Err(original) => Err(owner.shared.borrow_mut().original(original)),
        };
        if let Err(original) = &result {
            owner.shared.borrow_mut().content(original.clone());
        }
        CapturedFileAttempt {
            result,
            custody: owner.into_custody(),
        }
    }
    fn run_new(
        &self,
        predecessor: Predecessor,
        policy: ConstructionPolicy,
        capacities: &ConstructionCapacities,
        consumer: &mut dyn FinalizedConsumer,
        scope: TimingScope<'_>,
    ) -> ContentResult<ConstructedFile> {
        self.shared.borrow().ready()?;
        policy.validated()?;
        if *capacities != policy.capacities() {
            return Err(ContentError::InvalidRecord(
                "captured file policy capacities",
            ));
        }
        let facts = self
            .facts
            .ok_or(ContentError::InvalidRecord("unbound captured plan"))?;
        let input = Input::new(
            self.provider,
            &self.shared,
            facts,
            0,
            &[],
            self.base.as_ref(),
            None,
        )?;
        let mut runs = Complete {
            input,
            position: 0,
            sealed: false,
            exited: None,
            gap_ns: 0,
        };
        let base = self
            .base
            .as_ref()
            .ok_or(ContentError::InvalidRecord("captured base binding"))?;
        let root = predecessor
            .root(base)
            .map_err(|original| self.shared.borrow_mut().original(original))?;
        let client = base.client();
        let offered = root.map(|root| PredecessorBase::new(client.as_ref(), root));
        let result = construct_runs_with_predecessor(
            policy, capacities, &mut runs, offered, consumer, scope,
        );
        let gap_ns = runs.finish();
        {
            let mut owner = self.shared.borrow_mut();
            owner.work.chunk_ns = owner.work.chunk_ns.saturating_add(gap_ns);
        }
        result.map(|result| result.file)
    }
    fn bind(
        &mut self,
        workspace: &Workspace,
        records_scope: IndexedOperationRecordScope,
        paged: Paged<'_>,
    ) -> Result<Facts, WorkspaceError> {
        let started = Instant::now();
        let facts = self.bound(workspace, records_scope, paged);
        self.shared.borrow_mut().work.bind_ns = nanos(started);
        facts
    }
    fn bound(
        &mut self,
        workspace: &Workspace,
        records_scope: IndexedOperationRecordScope,
        paged: Paged<'_>,
    ) -> Result<Facts, WorkspaceError> {
        if workspace.route().engine() != self.reader.capture().engine()
            || records_scope.owner.engine() != workspace.route().engine()
        {
            return Err(OverlayError::Stale.into());
        }
        let mut base = workspace.base()?;
        self.base = Some(base.clone());
        if base.identity().0.to_bytes() != self.reader.root() {
            base = base.rebind(layerfs_content::filesystem::FilesystemRootId(
                ObjectId::from_bytes(&self.reader.root())?,
            ))?;
        }
        self.base = Some(base.clone());
        InodeIdentity::new(base.root().scope(), self.serial)?;
        let local = match paged.inode {
            Some(inode) => Some(inode.clone()),
            None => self.provider.captured_inode(self.reader, self.serial)?,
        };
        if local.as_ref().is_some_and(|inode| {
            inode.serial != self.serial || inode.kind != InodeKind::File || inode.nlink == 0
        }) {
            return Err(OverlayError::Missing.into());
        }
        let file = base.captured_file_in(self.serial, paged.window)?;
        if file.is_none() && local.is_none() {
            return Err(ContentError::PathNotFound.into());
        }
        if let Some(inode) = local.as_ref() {
            if self.reader.created_above(inode.born) == file.is_some() {
                return Err(ContentError::InvalidRecord("captured file creation binding").into());
            }
        }
        let (file_root, base_size) = match file {
            Some(file) => {
                let root = file.view.root();
                let size = file.view.logical_len();
                self.file = Some(file.view);
                self.shared.borrow_mut().work.classifications = 1;
                (Some(root), size)
            }
            None => (None, 0),
        };
        Ok(Facts {
            reader: self.reader,
            records_scope,
            serial: self.serial,
            scope: base.root().scope(),
            profile: base.root().profile(),
            file_root,
            base_size,
            final_size: local.as_ref().map_or(base_size, |inode| inode.size),
        })
    }
    /// Consumes one prepared plan with the caller's actual Store-derived policy
    /// and consumer. It neither saves/publishes history nor releases local owners.
    pub fn construct(
        self,
        policy: ConstructionPolicy,
        capacities: &ConstructionCapacities,
        consumer: &mut dyn FinalizedConsumer,
        scope: TimingScope<'_>,
    ) -> CapturedFileAttempt {
        let result = self.run(policy, capacities, consumer, scope);
        if let Err(original) = &result {
            self.shared.borrow_mut().content(original.clone());
        }
        CapturedFileAttempt {
            result,
            custody: self.into_custody(),
        }
    }
    fn run(
        &self,
        policy: ConstructionPolicy,
        capacities: &ConstructionCapacities,
        consumer: &mut dyn FinalizedConsumer,
        scope: TimingScope<'_>,
    ) -> ContentResult<ConstructedFile> {
        self.shared.borrow().ready()?;
        policy.validated()?;
        if *capacities != policy.capacities() {
            return Err(ContentError::InvalidRecord(
                "captured file policy capacities",
            ));
        }
        let facts = self
            .facts
            .ok_or(ContentError::InvalidRecord("unbound captured plan"))?;
        if !self.whole {
            context::verify(&self.shared, &self.context)?;
        }
        let input = Input::new(
            self.provider,
            &self.shared,
            facts,
            self.count,
            &self.context,
            self.base.as_ref(),
            self.file.as_ref().filter(|_| self.whole),
        )?;
        let next = self.file.as_ref().filter(|_| !self.whole);
        if let Some(view) = next {
            let client = self
                .base
                .as_ref()
                .ok_or(ContentError::InvalidRecord("captured base binding"))?
                .client();
            apply_indexed_edits_view(
                policy,
                capacities,
                client.as_ref(),
                IndexedEditRequest {
                    view,
                    edits: &input,
                    source: &input,
                },
                consumer,
                scope,
            )
        } else {
            let mut runs = Complete {
                input,
                position: 0,
                sealed: !self.whole,
                exited: None,
                gap_ns: 0,
            };
            let result = match &self.file {
                Some(stored) => construct_next_whole(
                    policy,
                    capacities,
                    stored,
                    facts.final_size,
                    &mut runs,
                    consumer,
                    scope,
                ),
                None => construct_runs(policy, capacities, &mut runs, consumer, scope)
                    .map(|result| result.file),
            };
            let gap_ns = runs.finish();
            {
                let mut owner = self.shared.borrow_mut();
                owner.work.chunk_ns = owner.work.chunk_ns.saturating_add(gap_ns);
            }
            result
        }
    }
    fn into_custody(self) -> CapturedFileCustody {
        let state = self.shared.into_inner();
        CapturedFileCustody {
            reader: self.reader,
            serial: self.serial,
            base: self.base,
            file: self.file,
            records: state.records.into_custody(),
            failure: state.failure,
            work: state.work,
        }
    }
}
