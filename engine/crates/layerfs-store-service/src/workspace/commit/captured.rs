//! The product Commit constructor: one captured namespace attempt inside the
//! unchanged driver. Its reader and operation owner are released only after
//! the driver's outcome is known; unresolved custody stays with the failure.
use super::pipeline::{Piped, QUEUE_SLOTS_PG, QUEUE_SLOTS_SQLITE};
use crate::store::{
    BoundWorkspace, CapturedConstruction, CommitError, CommitFailure, CommitOptions, CommitSuccess,
    ReleasedOwner, StoreOperation,
};
use crate::OwnerError;
use layerfs_content::{
    compare::ChangedDirectories,
    filesystem::{construction::statistics::LogicalChanges, FilesystemRootId},
    AuthenticatedObjects, ContentError, ContentResult, EditRecordApply, EditRecordChange,
    EditRecordKey, FilesystemResult, FinalizedConsumer, FinalizedObject, IndexedEditBacking,
    IndexedRecordPage, ObjectId,
};
use layerfs_overlay::Capture;
use layerfs_storage::{Save, SaveSink};
use layerfs_telemetry::timer::{Timing, TimingNode, TimingReport};
use layerfs_vfs::{
    CapturedNamespace, CapturedNamespaceAttempt, ConstructedObjects, WorkspaceError,
};
use std::{
    cell::RefCell,
    convert::Infallible,
    sync::{Arc, Mutex},
};

pub(super) struct Candidate {
    pub(super) root: FilesystemRootId,
    pub(super) logical: Option<CapturedLogical>,
}

/// One namespace's private notes budget (4 MiB), spilling past it to an
/// unlinked file in the Store's scratch folder.
pub(super) const COMMIT_NOTES_BYTES: usize = 4 * 1024 * 1024;

/// First original `MergeRecords` refusal (`PersistenceError`) of this Commit's
/// private notes. `MergeRecords` returns only a generic Content label through
/// `IndexedEditBacking`, so `CommitNotes` keeps its exact cause beside it.
pub(super) type CommitNotesFailure = Arc<Mutex<Option<layerfs_storage::port::PersistenceError>>>;

fn commit_notes_failure(
    slot: &CommitNotesFailure,
) -> Option<layerfs_storage::port::PersistenceError> {
    slot.lock().ok().and_then(|error| error.clone())
}

/// A failed post-build notes read reports the records' own `PersistenceError`
/// as `CommitError::Storage` (as a merge's records do), never the generic label.
pub(super) fn note_read_failure(
    label: impl Into<CommitError>,
    slot: &CommitNotesFailure,
) -> CommitError {
    match commit_notes_failure(slot) {
        Some(error) => CommitError::Storage(error.into()),
        None => label.into(),
    }
}

/// One private `MergeRecords` of a Commit's notes, retaining its first refusal.
struct CommitNotes {
    records: layerfs_persistence::MergeRecords,
    failure: CommitNotesFailure,
}

impl CommitNotes {
    fn outcome<T>(&self, result: ContentResult<T>) -> ContentResult<T> {
        if result.is_err() {
            if let Some(error) = self.records.failure() {
                if let Ok(mut slot) = self.failure.lock() {
                    if slot.is_none() {
                        *slot = Some(error.clone());
                    }
                }
            }
        }
        result
    }
}

impl IndexedEditBacking for CommitNotes {
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        let result = self.records.get(key);
        self.outcome(result)
    }

    fn get_many(&mut self, keys: &[EditRecordKey]) -> ContentResult<Vec<Option<Vec<u8>>>> {
        let result = self.records.get_many(keys);
        self.outcome(result)
    }

    fn entries_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Option<IndexedRecordPage>> {
        let result = self.records.entries_after(kind, after);
        self.outcome(result)
    }

    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        let result = self.records.apply(changes);
        self.outcome(result)
    }

    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        let result = self.records.keys_after(kind, after);
        self.outcome(result)
    }
}

pub(super) struct CapturedLogical {
    changes: LogicalChanges,
    notes: Box<dyn IndexedEditBacking + Send>,
    failure: CommitNotesFailure,
}

impl CapturedLogical {
    pub(super) fn matches(&self, before: FilesystemRootId, after: FilesystemRootId) -> bool {
        self.changes.matches(before, after)
    }

    pub(super) fn count(
        mut self,
        reader: &layerfs_storage::Reader<'_>,
        known: u64,
    ) -> Result<
        (
            u64,
            ChangedDirectories,
            Option<super::hints::CapturedBindings>,
        ),
        CommitError,
    > {
        let bindings = self.changes.take_bindings();
        let mut notes = self.notes;
        let counted = crate::store::changes::with_file_lengths(reader, |lengths| {
            self.changes.count(notes.as_mut(), known, lengths)
        });
        let (size, directories) =
            counted.map_err(|error| note_read_failure(error, &self.failure))?;
        let bindings = bindings
            .map(|b| super::hints::CapturedBindings::new(b, notes, Arc::clone(&self.failure)));
        Ok((size, directories, bindings))
    }
}

/// The Save's sink, and beside it the namespace objects this attempt
/// constructed. They stay with the attempt: nothing is placed in the shared
/// cache here, and a refused object ends construction as it did.
struct Staging<'s, 'a, 'c> {
    sink: SaveSink<'s, 'a>,
    constructed: Option<&'c mut ConstructedObjects>,
}
impl FinalizedConsumer for Staging<'_, '_, '_> {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        if let Some(constructed) = &mut self.constructed {
            constructed.offer(&object);
        }
        self.sink.accept(object)
    }
}

impl BoundWorkspace {
    /// Commits the shared published frontier: every locally published change,
    /// whichever process made it. One attempt. This thread holds the Save
    /// and publishes; the one construction producer runs the synchronous
    /// captured ports on the Store's construct pool (lazily grown up to
    /// four threads shared across Commits), never on a kernel
    /// receive or request-service worker.
    pub fn commit_captured(
        &self,
        options: &CommitOptions,
    ) -> Result<CommitSuccess, Box<CommitFailure>> {
        self.commit_captured_via(options, layerfs_history::CommitVia::Workspace)
    }
    /// One call: a quarantined PostgreSQL session reopens at most once in it.
    pub fn commit_captured_via(
        &self,
        options: &CommitOptions,
        via: layerfs_history::CommitVia,
    ) -> Result<CommitSuccess, Box<CommitFailure>> {
        self.commit_captured_identified(options, via, None)
    }
    /// Use the caller's lookup identity for this Workspace publication.
    pub fn commit_captured_attempt(
        &self,
        options: &CommitOptions,
        attempt: Option<layerfs_history::CommitAttempt>,
    ) -> Result<CommitSuccess, Box<CommitFailure>> {
        self.commit_captured_identified(options, layerfs_history::CommitVia::Workspace, attempt)
    }
    pub(crate) fn commit_captured_identified(
        &self,
        options: &CommitOptions,
        via: layerfs_history::CommitVia,
        attempt: Option<layerfs_history::CommitAttempt>,
    ) -> Result<CommitSuccess, Box<CommitFailure>> {
        layerfs_persistence::one_call(|| self.commit_captured_once(options, (via, attempt)))
    }
    fn commit_captured_once(
        &self,
        options: &CommitOptions,
        via: (
            layerfs_history::CommitVia,
            Option<layerfs_history::CommitAttempt>,
        ),
    ) -> Result<CommitSuccess, Box<CommitFailure>> {
        let mut admission = self.admit_commit()?;
        admission.mounted = via.0 != layerfs_history::CommitVia::Files;
        admission.attempt = via.1;
        let held = RefCell::new(None);
        // What construction staged for the shared cache. It is placed there
        // only by the publication callback; every other path drops it.
        // Before that, validation reads the candidate's own objects from it
        // (`Built`), never through the shared cache.
        let constructed: RefCell<Option<Arc<ConstructedObjects>>> = RefCell::new(None);
        let result = crate::telemetry::timed("commit", |timing| {
            self.commit_admitted(
                |save, capture, _| {
                    let mut slot = held.borrow_mut();
                    let mut staged = self.store.cache.constructed().ok();
                    let root = self.construct_captured(
                        save,
                        capture,
                        slot.insert(CapturedConstruction::default()),
                        staged.as_mut(),
                    )?;
                    *constructed.borrow_mut() = staged.map(Arc::new);
                    Ok(root)
                },
                || constructed.borrow().clone(),
                || {
                    // Validation has dropped its reader of the set by now; a
                    // set still shared is not admitted. Cache policy can lose
                    // a hit, never fail a known Commit.
                    let staged = constructed.borrow_mut().take().map(Arc::try_unwrap);
                    if let Some(Ok(staged)) = staged {
                        let _ = self.store.cache.admit_constructed(staged);
                    }
                },
                options,
                via,
                timing,
            )
        });
        let mut held = held.into_inner();
        match result {
            Ok(mut success) => {
                if let Some(held) = &mut held {
                    self.release_captured(held);
                }
                admission.released = held.as_ref().is_none_or(|held| !held.retained());
                success.namespace = held;
                Ok(success)
            }
            Err(mut failure) => {
                // A definite fold also settles a published writeback merge.
                // Unknown publication never permits a fold.
                if let (true, Some(held)) = (failure.locally_settled, &mut held) {
                    // The resolution is known done; its receipt is not kept
                    // past the releases.
                    self.release_captured(held);
                }
                admission.released =
                    failure.locally_settled && held.as_ref().is_none_or(|held| !held.retained());
                if let Some(intent) = &failure.intent {
                    admission.attempt = intent.meta.attempt;
                }
                failure.namespace = held;
                Err(failure)
            }
        }
    }
    /// The closure body. Acquired owners go to `held` before any later step
    /// can fail, and nothing here releases them.
    fn construct_captured(
        &self,
        save: &Save<'_>,
        capture: Capture,
        held: &mut CapturedConstruction,
        constructed: Option<&mut ConstructedObjects>,
    ) -> Result<Candidate, CommitError> {
        let planned_reads = self.store.batched_chain_reads();
        let locators = self.admitted.as_ref().map(|admitted| {
            std::sync::Arc::new(layerfs_storage::read::CapturedLocators::new(
                admitted.clone(),
            ))
        });
        let operation = self
            .captured_operation(locators.clone())
            .map_err(CommitError::Workspace)?;
        // Only Commit acquires these owners, one capture at a time, so the
        // capture's own generation is unique among their live requests.
        let request = u64::try_from(capture.generation.number())
            .ok()
            .filter(|number| *number != 0)
            .ok_or(CommitError::Context("capture generation as request"))?;
        let reader = self
            .job(|job_client: &crate::OwnerClient, route| {
                job_client.acquire_captured_reader(route, capture, request)
            })
            .map_err(CommitError::Owner)?;
        held.reader = Some(reader);
        let owner = self
            .job(|job_client: &crate::OwnerClient, job_route| {
                job_client.acquire_operation(job_route, request)
            })
            .map_err(CommitError::Owner)?;
        held.operation = Some(owner);
        let policy = self.store.policy().construction();
        let capacities = policy.capacities();
        let mut sink = Staging {
            sink: save.captured_sink(),
            constructed,
        };
        // The one producer runs on a thread of the Store's construct pool; this
        // thread keeps the Save and accepts what it builds (`pipeline`). The job
        // owns what it reads, and gives the operation back with its result.
        let history = Arc::clone(&self.store.history);
        // Private notes straight from the scratch folder setting: no Store
        // connection and no SQLite writer is taken to open them.
        let notes_scratch = self.store.commit_notes_scratch();
        let notes_failure: CommitNotesFailure = Arc::new(Mutex::new(None));
        let produce_failure = Arc::clone(&notes_failure);
        let piped = crate::telemetry::timed("captured.namespace", |scope| {
            let recording = scope.is_recording();
            let produce = move |objects: &dyn AuthenticatedObjects,
                                consumer: &mut dyn FinalizedConsumer| {
                let digests = super::digests::StoreDigests(&*history);
                let namespace_notes: Box<dyn IndexedEditBacking + Send> = Box::new(CommitNotes {
                    records: notes_scratch.begin(COMMIT_NOTES_BYTES),
                    failure: produce_failure.clone(),
                });
                let file_scratch = notes_scratch.clone();
                let file_notes = {
                    let file_failure = produce_failure.clone();
                    move |_serial: u64| {
                        Box::new(CommitNotes {
                            records: file_scratch.begin(COMMIT_NOTES_BYTES),
                            failure: file_failure.clone(),
                        }) as Box<dyn IndexedEditBacking>
                    }
                };
                let namespace = CapturedNamespace::new(
                    operation.workspace(),
                    operation.overlay(),
                    reader,
                    owner,
                    namespace_notes,
                    &file_notes,
                )
                .with_digests(&digests)
                .with_inode_read_ahead(planned_reads);
                if !recording {
                    let attempt =
                        namespace.construct_untimed(policy, &capacities, objects, consumer);
                    return (attempt, None, operation);
                }
                let (attempt, report) = Timing::record("producer", |root| {
                    Ok::<_, Infallible>(namespace.construct(
                        policy,
                        &capacities,
                        objects,
                        consumer,
                        root.child("construct"),
                    ))
                });
                let attempt = attempt.unwrap_or_else(|never| match never {});
                (attempt, Some(report), operation)
            };
            // A refused PostgreSQL demand or input window can leave objects
            // in the producer's private batch. Keep any acknowledged batches
            // in Save custody and drop that unsent batch.
            // The hand-over queue holds half a wave of the backend: 8 x
            // 256 KiB = 2 MiB on SQLite, where the Save writes 4 MiB waves,
            // and 32 x 256 KiB = 8 MiB on PostgreSQL, whose publications are
            // up to 16 MiB (#439).
            let queue_slots = match planned_reads {
                true => QUEUE_SLOTS_PG,
                false => QUEUE_SLOTS_SQLITE,
            };
            let piped = self.store.construct_pool.construct(
                save,
                &mut sink,
                locators.as_ref(),
                queue_slots,
                produce,
                move |(attempt, _, _)| !planned_reads || attempt.result.is_ok(),
            );
            if let Ok(Piped {
                produced: (_, Some(report), _),
                accept,
                ..
            }) = &piped
            {
                // First: the producer's tree can fill the recording.
                scope.attach(Some(TimingReport::from_root(TimingNode::new(
                    "save.accept",
                    *accept,
                ))));
                // The producer's tree keeps its place below this root.
                for node in report.root().map_or(&[][..], TimingNode::children) {
                    scope.attach(Some(TimingReport::from_root(node.clone())));
                }
            }
            Ok::<_, Infallible>(piped)
        })
        .unwrap_or_else(|never| match never {})
        .map_err(|_| CommitError::Context("commit construction thread not started"))?;
        let Piped {
            produced: (attempt, _, operation),
            rejected,
            handoff,
            ..
        } = piped;
        let CapturedNamespaceAttempt {
            mut result,
            logical_changes,
            notes,
            mut custody,
        } = attempt;
        // The Save refused an object the producer had already handed over:
        // its error is the first cause, as when construction stopped there.
        if rejected && result.is_ok() {
            result = Err(ContentError::OutputRejected);
        }
        held.work = Some(custody.work);
        held.handoff = handoff;
        // Exactly one slot holds the first original cause: the namespace's or
        // reader's, else the failing file's own or its record scope's, else
        // the namespace record scope's.
        let original = custody
            .failure
            .take()
            .or_else(|| {
                custody
                    .file
                    .as_mut()
                    .and_then(|file| file.failure.take().or_else(|| file.records.failure.take()))
            })
            .or_else(|| custody.records.failure.take());
        match classify(result, original, &operation, &notes_failure) {
            Ok(built) => {
                held.counters = Some(built.counters);
                let logical = logical_changes.map(|changes| CapturedLogical {
                    changes,
                    notes,
                    failure: notes_failure,
                });
                Ok(Candidate {
                    root: built.root,
                    logical,
                })
            }
            Err(error) => {
                held.custody = Some(Box::new(custody));
                Err(error)
            }
        }
    }
    /// Hands to the overlay's reclaim thread what a Commit's releases left
    /// queued: the captured generation's retired rows and the attempt's
    /// operation records. It returns without running a step. The daemon calls
    /// it after it answered the Commit. Without it the next job of this
    /// Workspace hands them over, and terminal close deletes them with the
    /// file. A failed step is retained as the Workspace's maintenance
    /// failure, as for any maintenance.
    pub fn reclaim(&self) -> Result<(), OwnerError> {
        self.job(|job_client: &crate::OwnerClient, route| job_client.reclaim(route))
    }
    /// The attempt's custody is dropped first, then the reader is released,
    /// then the operation owner. A release that is refused or fails stops the
    /// sequence; what it did not release stays named in the receipt. A done
    /// release's receipt is dropped at once. Neither release hands over the
    /// reclamation it readies: that follows the answer (`reclaim`).
    pub(super) fn release_captured(&self, held: &mut CapturedConstruction) {
        held.custody = None;
        if let Some(reader) = held.reader {
            if !self.released(
                |job_client: &crate::OwnerClient, route| {
                    job_client.release_captured_reader(route, reader)
                },
                held,
            ) {
                return;
            }
            held.reader = None;
            held.released.push(ReleasedOwner::Reader);
        }
        if let Some(owner) = held.operation {
            if self.released(
                |job_client: &crate::OwnerClient, job_route| {
                    job_client.release_operation_deferred(job_route, owner)
                },
                held,
            ) {
                held.operation = None;
                held.released.push(ReleasedOwner::Operation);
            }
        }
    }
    fn released(
        &self,
        command: impl FnOnce(&crate::OwnerClient, layerfs_vfs::Route) -> Result<(), crate::OwnerError>
            + Send,
        held: &mut CapturedConstruction,
    ) -> bool {
        match self.job(command) {
            Ok(()) => true,
            Err(error) => {
                held.release_error = Some(error);
                false
            }
        }
    }
}

/// A Commit's validation source: the canonical objects its construction
/// built, then the ordinary Workspace client for anything else (an inherited
/// base object, or one a merge or whiteout step built). The reading client
/// checks every identity, whichever answered.
pub(super) struct Built {
    pub(super) objects: Arc<ConstructedObjects>,
    pub(super) store: Arc<layerfs_vfs::CanonicalClient>,
}
impl AuthenticatedObjects for Built {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let mut values: Vec<Option<Vec<u8>>> = ids
            .iter()
            .map(|id| self.objects.object(*id).map(<[u8]>::to_vec))
            .collect();
        let missing: Vec<ObjectId> = ids
            .iter()
            .zip(&values)
            .filter(|(_, value)| value.is_none())
            .map(|(id, _)| *id)
            .collect();
        if !missing.is_empty() {
            let fetched = self.store.read_canonical_batch(&missing)?;
            if fetched.len() != missing.len() {
                return Err(ContentError::BatchCardinality {
                    requested: missing.len(),
                    returned: fetched.len(),
                });
            }
            let mut fetched = fetched.into_iter();
            for value in values.iter_mut().filter(|value| value.is_none()) {
                *value = fetched.next();
            }
        }
        values
            .into_iter()
            .map(|value| {
                value.ok_or(ContentError::BatchCardinality {
                    requested: ids.len(),
                    returned: 0,
                })
            })
            .collect()
    }
}

/// The producer's Content result on failure is only a label. The driver must
/// classify the first original cause, so it gets that cause as what it was:
/// an owner job's completion, the refusal that never admitted it, the Store
/// provider's exact failure, or the Content or Workspace error itself.
fn classify(
    result: ContentResult<FilesystemResult>,
    original: Option<WorkspaceError>,
    operation: &StoreOperation,
    notes_failure: &CommitNotesFailure,
) -> Result<FilesystemResult, CommitError> {
    // A notes backing failure otherwise surfaces only as NoteRecords' generic
    // Content label in `records.failure`; give it its exact storage cause.
    let note_cause = match (result.is_err(), commit_notes_failure(notes_failure)) {
        (true, Some(error)) if matches!(original, None | Some(WorkspaceError::Content(_))) => {
            Some(error)
        }
        _ => None,
    };
    if let Some(error) = note_cause {
        return Err(CommitError::Storage(error.into()));
    }
    // A base read that failed left its exact cause with the Store ports.
    let provider = || {
        operation
            .ports()
            .failure()
            .unwrap_or_else(|error| Some(Arc::new(error)))
    };
    let label = match (result, &original) {
        (Ok(built), None) => return Ok(built),
        (Ok(_), Some(_)) => ContentError::InvalidRecord("captured namespace result with a cause"),
        (Err(label), _) => label,
    };
    Err(original_cause(label, original, provider))
}

pub(super) fn original_cause(
    label: ContentError,
    original: Option<WorkspaceError>,
    provider: impl FnOnce() -> Option<Arc<crate::store::PortError>>,
) -> CommitError {
    match original {
        // The port's own typed cause: an owner job, the Store provider's
        // failure, or a History failure that keeps its exact class (a
        // definite pre-effect `Busy` is not an unknown outcome, #647).
        Some(WorkspaceError::Service(service)) => match crate::store::service_cause(service, label)
        {
            Ok(error) => error,
            Err(other) => CommitError::Workspace(WorkspaceError::Service(other)),
        },
        Some(WorkspaceError::Content(error)) => CommitError::Content {
            error,
            provider: provider(),
        },
        Some(original) => CommitError::Workspace(original),
        None => CommitError::Content {
            error: label,
            provider: provider(),
        },
    }
}
