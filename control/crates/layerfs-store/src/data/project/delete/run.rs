//! `project.delete`: a project is retired in its Store and its home entry is
//! removed (spec §4, §4.2, §5.1 and §10).
//!
//! The marker is the commit point. The caller first writes the durable intent
//! `store/<store>/delete/<project>.json` with
//! `{store, project, stack_id, deleted_ms, attempt_ms, state, op_id?}`, then marks the
//! Stack, releases admission, removes its home entry and unlinks the intent. A
//! retry reads the intent by the recorded Stack id, reuses its `deleted_ms`
//! and finishes the entry: `Marked` means this attempt marked a live Stack,
//! `Retired` means the marker was already there (including a hidden Store
//! project whose home entry is stale), and `Absent` means no live Stack is
//! there, so a retry finishing its sidecar removes the stale entry. A fresh
//! call with no sidecar that meets `Retired` or `Absent` is `NoSuchProject`
//! and keeps its entry. A lost worker reply is `Unknown`; the
//! intent stays and the retry classifies the Stack again. A home record or
//! listing whose Stack differs from the intent is a project made again under
//! the same name: the stale intent is discarded and the call is
//! `NoSuchProject`, so the re-created project and its entry are left alone
//! (spec §4).
//!
//! The worker op is `project.delete`; its frame is
//! `{store, stack_id, deleted_ms?, project?, op_id?, pending_retry?,
//! store_record?}`, and `project.delete.entry` removes only the worker's own
//! entry for a `marked` sidecar (frame `{store, stack_id, project?}`). The two
//! optional context fields are the ones the retired
//! `project.remove` call sent: the worker opens the Store under its own root
//! with the caller's `store_record`, and the project name lets its reply and
//! its own home entry name the project. The worker writes the marker,
//! removes its own entry and replies
//! `{kind, project, stack_id, deleted_ms, retired?}`; the caller removes its
//! own entry and echoes `home_entry_removed`.
//!
//! A caller retrying a sidecar it wrote *before* its admission (no marker
//! confirmed yet) that finds the row still live and no marker only settles:
//! it redoes the marker with the sidecar's `deleted_ms`, marks the sidecar
//! and keeps the caller and worker entries. The next call finds the marker
//! confirmed and finishes the entries. The normal delete and a retry whose
//! marker was already there remove the entries in the same call.
//!
//! A sidecar in `marked` is past the marker: only the entries remain. Its
//! retry takes no admission and writes no marker; it removes the worker's own
//! entry (through `project.delete.entry` when the Store runs there) and then
//! its home entry, then unlinks the receipt. Legacy `done` sidecars need no
//! Store call and only finish the caller's entry.
//!
//! The sidecar is written with its admission identity *before* the home path
//! admits the project scope (T4.6, `project.delete.admit` on the worker
//! route): a crash between the registered row and its reply then leaves the
//! identity on disk, so the retry re-registers the same row and settles it.
//! A live mount refuses with MountsActive and a live operation with Busy.
//! The pending receipt stays for retry. Each successful admission returns
//! a new registration for the marker. A refused retry cannot release the
//! earlier holder just because it knows the saved operation ID.
use crate::admin::open::args::OpenArgs;
use crate::admin::open::{lease, service};
use crate::admin::record::store::StoreRecord;
use crate::admin::route::executor::{self, Executor};
use crate::data::project::record::intent::{Pin, DELETE};
use crate::data::project::record::project::ProjectRecord;
use crate::Result;
use layerfs_history::{GcScopeKind, HistoryCatalog, HistoryError, LayerStackId};
use layerfs_home::disk::{now_ms, paths};
use layerfs_home::names::ProjectRef;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::sdk::{hex, unhex};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::history::gc_admission as store_admission;
use layerfs_store_service::history::project_delete::{delete_stack_with, Deletion};
use layerfs_store_service::lookup;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub use super::remote::listed_unknown;
use super::remote::{listed_on_worker, listed_stack, Remote};

/// The state the durable intent records (`pending`, `marked`, `done`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntentState {
    /// The identity is saved and the intent is durable; the marker may or may
    /// not have been written (a lost reply leaves this state).
    Pending,
    /// The marker is committed. The home entry may still be there.
    Marked,
    /// Legacy receipt. New deletions unlink directly after entry removal.
    Done,
}

impl IntentState {
    /// The state's file and frame text.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Marked => "marked",
            Self::Done => "done",
        }
    }

    /// The state `text` names, if any.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "pending" => Some(Self::Pending),
            "marked" => Some(Self::Marked),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

/// The durable delete intent at `store/<store>/delete/<project>.json`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Intent {
    /// The Store the project was in, as sent.
    pub store: String,
    /// The project's name in it, as sent.
    pub project: String,
    /// The LayerStack the home record held when the intent was written; a
    /// retry resolves the Store by this id, never by name.
    pub stack: LayerStackId,
    /// The `deleted_ms` the marker holds, or is asked to hold. A retry reuses
    /// this value; a `Retired` marker may replace it with its stored value.
    pub deleted_ms: i64,
    /// When this receipt was last written, in milliseconds.
    pub attempt_ms: i64,
    /// Where the attempt got to.
    pub state: IntentState,
    /// The project-scope admission this attempt took, when it took one. A
    /// retry re-registers the same identity, so a call whose reply was lost
    /// settles its own row instead of meeting it as another operation.
    pub op: Option<[u8; 16]>,
}

static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);

impl Intent {
    /// The intent's path in `home`.
    pub fn path(home: &Path, store: &str, project: &str) -> PathBuf {
        paths::store_dir(home, store)
            .join("delete")
            .join(format!("{project}.json"))
    }

    /// The intent of project `project` of Store `store`, or `None`.
    pub fn read(home: &Path, store: &str, project: &str) -> Result<Option<Self>> {
        let path = Self::path(home, store, project);
        let Some(value) = layerfs_home::disk::read_record(&path)? else {
            return Ok(None);
        };
        let malformed = || {
            refused(
                "InvalidInput",
                format!("project.delete intent {} is malformed", path.display()),
            )
        };
        if value.get_text("store") != Some(store) || value.get_text("project") != Some(project) {
            return Err(malformed());
        }
        let stack = value
            .get_text("stack_id")
            .and_then(unhex)
            .and_then(|bytes| LayerStackId::from_slice(&bytes).ok())
            .ok_or_else(malformed)?;
        let deleted_ms = value.get_int("deleted_ms").ok_or_else(malformed)?;
        let attempt_ms = value.get_int("attempt_ms").ok_or_else(malformed)?;
        let state = value
            .get_text("state")
            .and_then(IntentState::parse)
            .ok_or_else(malformed)?;
        let op = match value.get("op_id") {
            Some(SdkValue::Text(text)) => {
                let bytes = unhex(text).ok_or_else(malformed)?;
                Some(bytes.try_into().map_err(|_| malformed())?)
            }
            None => None,
            Some(_) => return Err(malformed()),
        };
        Ok(Some(Self {
            store: store.to_owned(),
            project: project.to_owned(),
            stack,
            deleted_ms,
            attempt_ms,
            state,
            op,
        }))
    }

    /// Writes the intent whole: a private temporary file, fsync, one rename,
    /// then the directory's fsync. A reader sees the old intent or the new
    /// one, never a part of either.
    pub fn write(home: &Path, intent: &Self) -> Result<()> {
        // Old homes may still need local cleanup. Never publish another
        // terminal receipt or overwrite an existing marker with one.
        if intent.state == IntentState::Done {
            return Err(refused("InvalidInput", "legacy done receipt is read-only"));
        }
        let path = Self::path(home, &intent.store, &intent.project);
        let parent = path
            .parent()
            .ok_or_else(|| refused("Failed", "a delete intent needs a folder"))?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(failed)?;
        let unique = NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(
            ".{}.{}.{}.tmp",
            intent.project,
            std::process::id(),
            unique
        ));
        let mut fields: Vec<(String, SdkValue)> = vec![
            ("store".to_owned(), SdkValue::text(&intent.store)),
            ("project".to_owned(), SdkValue::text(&intent.project)),
            (
                "stack_id".to_owned(),
                SdkValue::text(hex(&intent.stack.to_bytes())),
            ),
            ("deleted_ms".to_owned(), SdkValue::Int(intent.deleted_ms)),
            ("attempt_ms".to_owned(), SdkValue::Int(intent.attempt_ms)),
            ("state".to_owned(), SdkValue::text(intent.state.as_str())),
        ];
        if let Some(op) = intent.op {
            fields.push(("op_id".to_owned(), SdkValue::text(hex(&op))));
        }
        let value = SdkValue::Map(fields);
        let mut text = layerfs_home::json::print(&value);
        text.push('\n');
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(failed)?;
        let written = file
            .write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(failed);
        drop(file);
        let renamed = written.and_then(|()| fs::rename(&temporary, &path).map_err(failed));
        if let Err(refusal) = renamed {
            let _ = fs::remove_file(&temporary);
            return Err(refusal);
        }
        // the directory entry is durable too; a filesystem that cannot
        // fsync a directory has already made the rename durable
        let _ = File::open(parent).and_then(|folder| folder.sync_all());
        Ok(())
    }

    /// Removes the intent, if it is there.
    pub fn unlink(home: &Path, store: &str, project: &str) -> Result<()> {
        let path = Self::path(home, store, project);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(failed(error)),
        }
        if let Some(parent) = path.parent() {
            let _ = File::open(parent).and_then(|folder| folder.sync_all());
        }
        Ok(())
    }

    /// Drops an intent that no longer describes the home record (a project
    /// made again under the same name).
    pub fn discard(home: &Path, store: &str, project: &str) -> Result<()> {
        Self::unlink(home, store, project)
    }
}

/// The project-scope admission `project.delete` takes before its sidecar and
/// marker: the admission row's operation identity, reused by the marker so the
/// one row is excluded from its own scan and released once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Admission {
    /// The `gc_intent` operation identity.
    pub op: [u8; 16],
    /// Registration returned by the Store. Older callers use zero.
    pub generation: Option<i64>,
    /// The project scope it holds.
    pub stack: LayerStackId,
}

impl Admission {
    /// One admission of `stack` under operation `op`.
    pub const fn new(stack: LayerStackId, op: [u8; 16]) -> Self {
        Self {
            op,
            stack,
            generation: None,
        }
    }

    // A provider without admission still admits in the marker. A real
    // provider's own Unsupported must refuse (#776 C1).
    pub(super) fn register(
        self,
        history: &dyn HistoryCatalog,
        project: Option<&str>,
        fenced: bool,
    ) -> Result<Self> {
        let intent = store_admission::project_removal_at(self.stack, self.op, project);
        let registered = if fenced {
            history
                .gc_register_writer(intent, None)
                .map(|(label, _)| label.generation)
        } else {
            history.gc_register(&intent).map(|()| 0)
        };
        match registered {
            Ok(generation) => Ok(Self {
                generation: Some(generation),
                ..self
            }),
            Err(error) if error.no_admission() => Ok(self),
            Err(error) => {
                let entity = project
                    .map(std::borrow::Cow::Borrowed)
                    .unwrap_or_else(|| std::borrow::Cow::Owned(hex(self.stack.as_slice())));
                Err(lookup::history_in(
                    error,
                    GcScopeKind::Project,
                    &entity,
                    None,
                    Some(&self.op),
                ))
            }
        }
    }
}

/// The Store side of one `project.delete` attempt and the caller's entry
/// removal, as one seam so the home path is testable without a Store.
pub trait Effects {
    /// Takes the project-scope admission under `op`, the identity the sidecar
    /// recorded before this call: a live mount is `MountsActive` with its
    /// holders, a live operation `Busy`, an uncertain owner `Unresolved`. A
    /// refusal registers nothing under a new identity, and a retry
    /// re-registers `op`'s own row instead of meeting it as another
    /// operation. `project` names the row, so a later caller meeting it
    /// reports `{kind: "project", name}` rather than the hex LayerStack id.
    fn admit(&mut self, stack: LayerStackId, op: [u8; 16], project: &str) -> Result<Admission>;

    /// Releases `admission` on every exit path: success, refusal and an
    /// unknown Store outcome. A provider without admission releases nothing.
    fn release(&mut self, admission: Admission) -> Result<()>;

    /// Returns the marker outcome and whether worker cleanup is outstanding.
    /// Marks (or reclassifies) `admission`'s Stack, reusing the admission's
    /// operation identity. A retry passes the intent's `deleted_ms`.
    /// `pending_retry` is true when the caller is retrying a sidecar written
    /// before it admitted (no marker confirmed yet): the worker route then
    /// keeps its own entry, as the caller keeps its home entry.
    fn mark(
        &mut self,
        admission: Admission,
        deleted_ms: i64,
        pending_retry: bool,
    ) -> Result<(Deletion, bool)>;

    /// Removes the Store-side home entry a `marked` sidecar still names: the
    /// worker's own entry when the Store runs there, nothing on the local
    /// route, where that entry is the caller's home entry. The marker is
    /// already durable, so this takes no admission and writes no marker
    /// (spec §5.1).
    fn settle(&mut self, _stack: LayerStackId) -> Result<()> {
        Ok(())
    }

    /// Removes the caller's home entry; `Ok(())` when nothing remains.
    fn remove_entry(&mut self, entry: &Path) -> Result<()>;
}

/// `{kind: "Removed", project, deleted_ms, home_entry_removed}` (spec §10;
/// `home_entry_removed: false` is still success, the marker being the commit
/// point).
fn removed(store: &str, project: &str, deleted_ms: i64, home_entry_removed: bool) -> SdkValue {
    SdkValue::map([
        ("kind", SdkValue::text("Removed")),
        ("project", SdkValue::text(format!("{store}/{project}"))),
        ("deleted_ms", SdkValue::Int(deleted_ms)),
        ("home_entry_removed", SdkValue::Bool(home_entry_removed)),
    ])
}

// A successful marker and release leave only local cleanup. A crash before
// unlink still has the exact admission identity. A retry classifies the
// recorded Stack in the Store, including when its home entry is gone.
fn finish_entry(
    home: &Path,
    saved: &Intent,
    deleted_ms: i64,
    deferred: bool,
    pin: Option<&Pin>,
    effects: &mut dyn Effects,
) -> Outcome {
    let (store, project) = (saved.store.as_str(), saved.project.as_str());
    // Publication and release have already been confirmed. A home lock
    // failure leaves the original receipt for the next explicit retry.
    let Ok(_lock) = layerfs_home::lock::home::take(home) else {
        return Ok(removed(store, project, deleted_ms, false));
    };
    if Intent::read(home, store, project).ok().flatten().as_ref() != Some(saved) {
        return Ok(removed(store, project, deleted_ms, false));
    }
    // A malformed entry is a cleanup failure, never a failed Store marker.
    let clearable = match ProjectRecord::read(home, store, project) {
        Ok(Some(entry)) => match pin {
            Some(Pin::Claimed(owner)) => owner.owned_op(&entry).is_some(),
            Some(Pin::Retry(_)) => false,
            None => {
                let changed = entry.stack_id().is_some_and(|stack| stack != saved.stack);
                let claimed = entry.op().is_some_and(|op| op.name() != DELETE);
                !changed && !claimed
            }
        },
        Ok(None) => true,
        Err(_) => false,
    };
    let cleared = !deferred
        && clearable
        && effects
            .remove_entry(&paths::project_dir(home, store, project))
            .is_ok();
    if cleared {
        Intent::unlink(home, store, project)?;
    } else if saved.state == IntentState::Pending {
        // Only an unfinished cleanup needs a receipt that skips admission.
        let mut remaining = saved.clone();
        remaining.deleted_ms = deleted_ms;
        remaining.state = IntentState::Marked;
        remaining.attempt_ms = now_ms();
        Intent::write(home, &remaining)?;
    }
    Ok(removed(store, project, deleted_ms, cleared))
}

/// Runs `project.delete` for a home entry whose Store side is `effects`.
///
/// `stack` is the Stack id the Store lists for the project, or the record's
/// id on a worker route, where the caller cannot list. A fresh call without
/// one is `NoSuchProject`: only a same-home retry, through its durable
/// intent, resolves a retired Stack (spec §4, §4.2). A listing or record that
/// names a different Stack than the sidecar is a re-created project: the
/// sidecar is discarded and the call is `NoSuchProject`, so that project's
/// entry is never touched. The same function serves the local and worker
/// routes, and a fake in tests.
///
/// The identity save and then the sidecar, naming the admission, precede the
/// project scope's admission and the marker: a live mount is `MountsActive`
/// with its holders and a live operation `Busy`, reported with the pending
/// sidecar kept and no marker. The admission is released on every exit path.
pub fn delete_with(
    home: &Path,
    store: &str,
    project: &str,
    stack: Option<LayerStackId>,
    effects: &mut impl Effects,
) -> Outcome {
    delete_pinned(home, store, project, stack, None, effects)
}

/// A retry without a home entry can only act on the exact receipt it saw
/// under the home lock. A fresh listing never authorizes a new deletion.
pub fn delete_pinned(
    home: &Path,
    store: &str,
    project: &str,
    stack: Option<LayerStackId>,
    pin: Option<&Pin>,
    effects: &mut impl Effects,
) -> Outcome {
    let missing = || refused("NoSuchProject", format!("no project {store}/{project}"));
    let retry = match pin {
        Some(Pin::Retry(saved)) => Some(saved),
        _ => None,
    };
    let guard = retry
        .map(|_| layerfs_home::lock::home::take(home))
        .transpose()?;
    let record = ProjectRecord::read(home, store, project)?;
    let record_stack = match pin {
        Some(Pin::Claimed(owner)) => {
            if record.as_ref().and_then(|r| owner.owned_op(r)).is_none() {
                return Err(refused("Conflict", "delete claim changed"));
            }
            owner.stack
        }
        _ => record.as_ref().and_then(ProjectRecord::stack_id),
    };
    let intent = Intent::read(home, store, project)?;
    if retry.is_some() && (record.is_some() || intent.as_ref() != retry) {
        return Err(refused("Unresolved", "project delete receipt changed"));
    }

    drop(record);
    // The Stack the name resolves to now: the caller's listing first, then
    // the record. A different Stack id for the same name is a project made
    // again: the stale intent must not touch its entry, so it is discarded
    // and the call is `NoSuchProject` (spec §4). The listing is checked too:
    // a re-created project whose home record is missing or names no Stack
    // must not be deleted by an older intent.
    let current_stack = stack.or(record_stack);
    if let (Some(stale), Some(current)) = (&intent, current_stack) {
        if stale.stack != current {
            Intent::discard(home, store, project)?;
            if pin.and_then(Pin::claim).is_some_and(|c| c.prior.is_some()) {
                return Err(refused(
                    "Unresolved",
                    "stale receipt during interrupted Init",
                ));
            }
            return Err(missing());
        }
    }

    if let (Some(listed), Some(cached)) = (stack, record_stack) {
        if listed != cached {
            return Err(refused("Unresolved", "project Stack changed during delete"));
        }
    }

    // A dead Init can predate a different Stack using the same name.
    if stack.is_some() && record_stack.is_none() && intent.is_none() {
        return Err(refused("Unresolved", "live project has no home identity"));
    }

    // Only pending retries re-enter admission. A fresh call needs a live
    // Stack. A settled receipt needs entry cleanup alone.
    let pending_retry = intent.is_some();
    let mut current = match intent {
        Some(saved) if saved.state != IntentState::Pending => {
            drop(guard);
            if saved.state == IntentState::Marked {
                effects.settle(saved.stack)?;
            }
            return finish_entry(home, &saved, saved.deleted_ms, false, pin, effects);
        }
        Some(saved) => saved,
        None => {
            let stack = stack.ok_or_else(missing)?;
            let now = now_ms();
            Intent {
                store: store.to_owned(),
                project: project.to_owned(),
                stack,
                deleted_ms: now,
                attempt_ms: now,
                state: IntentState::Pending,
                op: None,
            }
        }
    };
    // Save identity before admission so a lost reply can reuse its row.
    let stack = current.stack;
    let saved_op = current.op.is_some();
    let op = current.op.unwrap_or_else(store_admission::op_id);
    // Only a fresh or pre-op_id receipt needs a durable write.
    if !saved_op {
        current.op = Some(op);
        current.attempt_ms = now_ms();
        Intent::write(home, &current)?;
    }
    // An orphan retry has no project claim. Pin the saved receipt inode
    // without waiting so two callers cannot admit and release the same op.
    let _receipt = if retry.is_some() {
        let path = Intent::path(home, store, project);
        Some(
            layerfs_home::lock::entity::try_current(&path, true)?
                .ok_or_else(|| refused("Busy", "project delete retry in progress"))?,
        )
    } else {
        None
    };
    drop(guard);
    let admission = match effects.admit(stack, op, project) {
        Ok(admission) => admission,
        // A saved ID may still belong to an uncertain predecessor. Only
        // successful re-admission authorizes its release. A lost answer
        // leaves the receipt in place for the next explicit retry.
        Err(refusal) if saved_op => return Err(refusal),
        Err(refusal) => {
            let released = effects.release(Admission::new(stack, op));
            return Err(crate::admin::record::intent::with_settle(refusal, released));
        }
    };
    // Keep the pending receipt through release. A lost release reply must
    // leave the operation id available to the next explicit attempt.
    let attempt = effects.mark(admission, current.deleted_ms, pending_retry);
    let released = effects.release(admission);
    let (deletion, cleanup_pending) = match (attempt, released) {
        (Ok(deletion), Ok(())) => deletion,
        (Err(error), Ok(())) | (Ok(_), Err(error)) => return Err(error),
        (Err(error), Err(cause)) => {
            return Err(SdkRefusal {
                message: format!(
                    "{}; releasing the project admission: {}",
                    error.message, cause.message
                ),
                ..error
            });
        }
    };
    let marked = matches!(deletion, Deletion::Marked { .. });
    if !pending_retry && !marked && !cleanup_pending {
        let _lock = layerfs_home::lock::home::take(home)?;
        if Intent::read(home, store, project)?.as_ref() != Some(&current) {
            return Err(refused("Unresolved", "project delete receipt changed"));
        }
        Intent::unlink(home, store, project)?;
        return Err(missing());
    }
    let deleted_ms = deletion.deleted_ms(current.deleted_ms);
    finish_entry(
        home,
        &current,
        deleted_ms,
        cleanup_pending || (pending_retry && marked),
        pin,
        effects,
    )
}

/// Removes a directory tree, treating an absent entry as removed.
pub(super) fn remove_tree(entry: &Path) -> Result<()> {
    match fs::remove_dir_all(entry) {
        Ok(()) => {
            layerfs_home::record::generation::moved_above(entry);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failed(format!("removing {}: {error}", entry.display()))),
    }
}

/// The Store-side opens of `project.delete` in this process.
struct Local {
    project: String,
    open: OpenArgs,
}

impl Effects for Local {
    fn admit(&mut self, stack: LayerStackId, op: [u8; 16], project: &str) -> Result<Admission> {
        // the removal's admission compares placed mount intents with the
        // caller's place view, as `Remote` sends it
        let open = &self.open;
        crate::admin::route::place_view::scoped(open, || {
            service::with_service(open, |service| {
                Admission::new(stack, op).register(service.store.history(), Some(project), true)
            })
        })
    }

    fn release(&mut self, admission: Admission) -> Result<()> {
        service::with_service(&self.open, |service| {
            match service
                .store
                .history()
                .gc_release_project(layerfs_history::WriterLabel {
                    op: admission.op,
                    generation: admission.generation.unwrap_or_default(),
                }) {
                Ok(()) | Err(HistoryError::Unsupported(_)) => Ok(()),
                Err(error) => Err(lookup::history_in(
                    error,
                    GcScopeKind::Project,
                    &self.project,
                    None,
                    Some(&admission.op),
                )),
            }
        })
    }

    fn mark(
        &mut self,
        admission: Admission,
        deleted_ms: i64,
        _pending_retry: bool,
    ) -> Result<(Deletion, bool)> {
        let label = admission
            .generation
            .map(|generation| layerfs_history::WriterLabel {
                op: admission.op,
                generation,
            });
        let open = &self.open;
        crate::admin::route::place_view::scoped(open, || {
            service::with_service(open, |service| {
                delete_stack_with(
                    &service.store,
                    admission.stack,
                    deleted_ms,
                    Some(&self.project),
                    label,
                )
                .map(|deletion| (deletion, false))
            })
        })
    }

    fn remove_entry(&mut self, entry: &Path) -> Result<()> {
        remove_tree(entry)
    }
}

/// The Store-side opens of `project.delete` in a sqlite Store's worker.
///
/// `project.delete(project)`: retires project `project` in its Store and
/// removes the caller's home entry. The marker is the commit point; a home
/// removal failure is success with `home_entry_removed: false`, and the
/// durable intent lets a same-home retry finish it.
pub fn delete(
    home: &Path,
    pin: &Pin,
    project: &ProjectRef,
    related: crate::users::Related,
) -> Outcome {
    let store = project.store.as_str();
    let name = project.project.as_str();
    let record = StoreRecord::read(home, store)?;
    // §5: a recorded Sandbox is another user of the project, even with
    // nothing mounted; refuse before the sidecar and the marker.
    if record.is_some() || pin.claim().is_some() {
        (related.can_remove_project)(home, project.to_string().as_str())?;
    }
    record
        .ok_or_else(|| refused("NoSuchStore", format!("no Store named {store}")))?
        .unblocked()?;
    // Only the leased Store record is needed during admission and marking.
    let (_lease, record) = lease::claim(home, store)?;
    match executor::plan(home, record.store_ref()?)? {
        Executor::Local => {
            let open = OpenArgs::of_record(home, store, &record)?.with_project(name);
            // A stale home record alone cannot authorize a fresh local delete.
            let stack = listed_stack(&open, name)?;
            let mut effects = Local {
                project: name.to_owned(),
                open,
            };
            delete_pinned(home, store, name, stack, Some(pin), &mut effects)
        }
        Executor::Worker(worker) => {
            // An interrupted Init reserved a Stack before dispatch. Only the
            // worker can confirm which Stack was actually published.
            let claim = pin.claim();
            let mut stack = match claim {
                Some(owner) if owner.prior.is_none() && owner.stack.is_some() => owner.stack,
                _ => listed_on_worker(home, name, &record)?,
            };
            // The worker can publish between the first listing and discard.
            // Fence the staged copy before relying on absence, even on retry.
            let prior = claim.and_then(|owner| owner.prior.as_ref());
            if let Some(init) = prior.filter(|_| stack.is_none()) {
                let args = init.args();
                if let Some(copy) = args.get_text("copy") {
                    use crate::admin::record::settle::discard_init_staged_copy;
                    let machine = record
                        .sqlite_machine()
                        .filter(|m| args.get_text("machine") == Some(*m))
                        .ok_or_else(|| refused("Unresolved", "worker changed during Init"))?;
                    discard_init_staged_copy(home, store, name, machine, copy)?;
                    stack = listed_on_worker(home, name, &record)?;
                }
            }
            let mut effects = Remote {
                worker,
                store: store.to_owned(),
                project: name.to_owned(),
                store_record: record,
                place: crate::admin::route::place_view::encoded_from_home(home),
            };
            delete_pinned(home, store, name, stack, Some(pin), &mut effects)
        }
    }
}
