//! Placed mount intents a Store's admission compares (beside
//! [`super::place_view`]): ending the one a stopped Sandbox's Workspace left
//! and settling those of a machine incarnation proven dead.
use crate::admin::open::args::OpenArgs;
use crate::admin::open::service::with_service;
use crate::Result;
use layerfs_home::reply::outcome::failed;
use layerfs_protocol::sdk::SdkValue;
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
) -> Result<usize> {
    discard(args, &[(branch, workspace)])
}

/// Ends exactly the recorded `(Branch, Workspace)` mount rows in one Store
/// session. Rows already released or marked uncertain are not selected, so a
/// retry after any completed prefix is a no-op for that prefix. Other
/// Workspaces, Branches and the Store's committed contents are not touched.
pub fn discard(args: &OpenArgs, bound: &[(layerfs_history::BranchId, [u8; 32])]) -> Result<usize> {
    if bound.is_empty() {
        return Ok(0);
    }
    with_service(args, |service| {
        let mut ended = 0;
        for (branch, workspace) in bound {
            ended += discard_one(service.store.history(), *branch, *workspace)?;
        }
        Ok(ended)
    })
}

/// [`discard`] in a PostgreSQL Store, of Workspaces bound by project and
/// Branch name, for a caller whose own answer waits for it: on one session,
/// which closes at a reach check's limit whatever the server does
/// (`reader::writes_in_time`). What is not ended by then stays for the
/// Store's admission.
pub fn discard_in_time<'a>(
    args: &OpenArgs,
    bound: impl Iterator<Item = ([u8; 32], &'a str, &'a str)>,
) -> Result<()> {
    use crate::backend::postgresql::reader;
    let _lease = crate::admin::open::service::lease_of(args)?;
    let handles = reader::writes_in_time(args)?;
    for (workspace, project, branch) in bound {
        // a Branch removed since holds no mount
        if let Ok((branch, _)) = reader::branch_on(&handles, (project, branch)) {
            discard_one(&handles.history, branch, workspace)?;
        }
    }
    Ok(())
}

/// How many mount rows of `workspace` on `branch` it ended in `catalog`.
fn discard_one(
    catalog: &dyn layerfs_history::HistoryCatalog,
    branch: layerfs_history::BranchId,
    workspace: [u8; 32],
) -> Result<usize> {
    let scope = layerfs_history::GcScopeKind::Branch;
    let intents = (catalog.gc_intents(scope, branch.as_slice())).map_err(failed)?;
    let left = intents.iter().filter(|intent| {
        intent.kind == layerfs_history::GcIntentKind::Mount && intent.workspace == Some(workspace)
    });
    let mut ended = 0;
    for intent in left {
        layerfs_store_service::history::gc_admission::release_or_mark(catalog, &intent.op_id)
            .map_err(failed)?;
        ended += 1;
    }
    Ok(ended)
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
) -> Result<SdkValue> {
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
