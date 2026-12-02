//! Placed mount intents a Store's admission compares (beside
//! [`super::place_view`]): ending the one a stopped Sandbox's Workspace left
//! and settling those of a machine incarnation proven dead.
use crate::admin::open::args::OpenArgs;
use crate::admin::open::service::with_service;
use layerfs_history::HistoryError;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// Ends the mount intent Workspace `workspace` of Branch `branch` left in
/// the Store `args` names, if one remains: a forced `sandbox.remove` calls
/// it once the Sandbox whose daemon owned the intent is stopped, so the
/// intent does not refuse every later compaction (RC-B F1). Each one left
/// is released once, or marked uncertain when the Store refuses the delete
/// (`release_or_mark`, the daemon's own unmount release); answers how many
/// there were. Nothing is retried.
pub fn end_mount(
    args: &OpenArgs,
    branch: layerfs_history::BranchId,
    workspace: [u8; 32],
) -> Result<usize, SdkRefusal> {
    with_service(args, |service| {
        let catalog = service.store.history();
        let scope = layerfs_history::GcScopeKind::Branch;
        let intents = catalog
            .gc_intents(scope, branch.as_slice())
            .map_err(failed)?;
        let left = intents.iter().filter(|intent| {
            intent.kind == layerfs_history::GcIntentKind::Mount
                && intent.workspace == Some(workspace)
        });
        let mut ended = 0;
        for intent in left {
            layerfs_store_service::history::gc_admission::release_or_mark(catalog, &intent.op_id)
                .map_err(failed)?;
            ended += 1;
        }
        Ok(ended)
    })
}

/// Settles the intents at `machine` the ordered `incarnation` proves dead,
/// where that Store's calls run: this process when the Store lives here, else
/// the machine's worker. The home recorded the incarnation in the
/// `MachineRecord` before this call. One bounded call per Store; a failure is
/// reported, never retried.
pub fn reconcile_machine(
    home: &Path,
    store: &str,
    machine: &str,
    incarnation: &str,
) -> Result<SdkValue, SdkRefusal> {
    // The host holds the Store's lease while it sends the call, as
    // `store_call` does; a Store an operation is moving is left, never retried.
    let (_lease, record) = crate::admin::open::lease::claim(home, store)?;
    let store_ref = record.store_ref()?;
    match crate::admin::route::executor::plan(home, store_ref)? {
        crate::admin::route::executor::Executor::Local => {
            let args = OpenArgs::of_record(home, store, &record)?;
            // the reconcile compares placed mount intents: it reads the view
            crate::admin::route::place_view::scoped(&args, || {
                with_service(&args, |service| {
                    layerfs_store_service::history::gc_admission::reconcile_machine(
                        service.store.history(),
                        machine,
                        incarnation,
                    )
                    .map(|reconcile| {
                        layerfs_store_service::history::gc_admission::reconcile_value(&reconcile)
                    })
                    .map_err(layerfs_store_service::lookup::history)
                })
            })
        }
        crate::admin::route::executor::Executor::Worker(mut worker) => {
            let mut fields = vec![
                ("store".to_owned(), SdkValue::text(store)),
                ("store_record".to_owned(), record.to_record().clone()),
                ("machine".to_owned(), SdkValue::text(machine)),
                ("incarnation".to_owned(), SdkValue::text(incarnation)),
            ];
            if let Some(place) = crate::admin::route::place_view::encoded_from_home(home) {
                fields.push(("place_view".to_owned(), place));
            }
            let request = SdkValue::Map(fields);
            worker.call("store.reconcile", request, &mut |_: SdkValue| {})
        }
    }
}

/// Why [`with_name_key`] did not run its body, or why its key section could
/// not finish: the boundary design D's condition 3 reports (#848 §6.5).
#[derive(Clone, Debug)]
pub enum NameKeyError {
    /// The Store could not be opened from this process: a non-host SQLite
    /// Store whose directory this home cannot see, a missing Store, a
    /// filesystem that does not carry SQLite locks, or an open that failed.
    /// Nothing was read, taken or written.
    StoreUnreadable(SdkRefusal),
    /// The Store is open but its kind-5 name key is held by the opposite
    /// mode, or the Store itself is busy with another holder. Nothing was
    /// read, taken or written.
    Busy(SdkRefusal),
    /// The body ran and refused, or its key could not be released after it.
    /// The body's effect (if any) stands: the caller must not treat this as
    /// nothing having run.
    Body(SdkRefusal),
}

impl NameKeyError {
    /// The refusal this failure carries, for the caller's own answer.
    #[must_use]
    pub fn refusal(&self) -> &SdkRefusal {
        match self {
            Self::StoreUnreadable(refusal) | Self::Busy(refusal) | Self::Body(refusal) => refusal,
        }
    }
}

/// What one key section produced: the body's value, or the failure after it.
enum Ran<T> {
    Body(T),
    Failed(NameKeyError),
}

/// [`with_name_key`]'s failure before the body: a Store that cannot be opened
/// here is unreadable, a Store that is open but refuses the key is busy with
/// another holder. Both ran nothing.
fn open_failure(refusal: SdkRefusal) -> NameKeyError {
    if refusal.code == "Busy" {
        NameKeyError::Busy(refusal)
    } else {
        NameKeyError::StoreUnreadable(refusal)
    }
}

/// [`with_name_key`]'s failure taking the key: only the opposite mode is
/// another holder; a Store that cannot give the key at all is unreadable.
fn key_failure(error: HistoryError) -> NameKeyError {
    match error {
        HistoryError::Busy => NameKeyError::Busy(refused(
            "Busy",
            "another holder has the kind-5 name key; the sweep leaves this name to the next scan",
        )),
        other => NameKeyError::StoreUnreadable(failed(other)),
    }
}

/// Runs `body` against the Store `args` names while holding Sandbox
/// `sandbox`'s kind-5 name key (design D, #848 §6.5): shared for a
/// registration, exclusive for the sweep. The Store service stays open for the
/// whole body, so the key covers the record check, the fresh per-generation
/// read, the phase marker and the deletes the sweep runs inside it, and is
/// released only when the body returns.
///
/// # Errors
///
/// [`NameKeyError::StoreUnreadable`] when the Store cannot be opened from this
/// process (a non-host SQLite Store whose directory is not visible here),
/// [`NameKeyError::Busy`] when the key is held by the opposite mode or the
/// Store is busy with another holder, and [`NameKeyError::Body`] when the body
/// refuses or the key cannot be released after it.
pub fn with_name_key<T>(
    args: &OpenArgs,
    sandbox: &str,
    exclusive: bool,
    body: impl FnOnce(&dyn layerfs_history::HistoryCatalog) -> Result<T, SdkRefusal>,
) -> Result<T, NameKeyError> {
    let ran = with_service(args, |service| {
        let history = service.store.history();
        let key = match history.gc_name_key(sandbox, exclusive) {
            Ok(key) => key,
            Err(error) => return Ok(Ran::Failed(key_failure(error))),
        };
        // The body's answer and the key's release stay apart: a release
        // failure never hides what the body already did.
        let result = body(history);
        let released = key.release().map_err(failed);
        match (result, released) {
            (Ok(value), Ok(())) => Ok(Ran::Body(value)),
            (Err(refusal), _) | (Ok(_), Err(refusal)) => {
                Ok(Ran::Failed(NameKeyError::Body(refusal)))
            }
        }
    });
    match ran {
        Ok(Ran::Body(value)) => Ok(value),
        Ok(Ran::Failed(failure)) => Err(failure),
        Err(refusal) => Err(open_failure(refusal)),
    }
}
