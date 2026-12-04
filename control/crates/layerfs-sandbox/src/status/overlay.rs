//! The inspect kind `overlay_sizes` (layerfs-project#178 `overlay_bytes`):
//! the size of each Workspace's overlay file, read on the side that holds
//! the Sandbox's run folder for a caller that holds the Workspace records
//! (the home, for a Sandbox whose daemon it reaches directly), with what
//! that side sees of the Sandbox's daemon process: whether it runs, since
//! when, and its cgroup's usage (layerfs-project#164). This file
//! is the kind's routing: its name, its request `{ sandbox, namespaces }`
//! and the home-side call. The read itself is one `lstat` of
//! `<run folder>/overlay/<namespace>.sqlite` per Workspace: the file is
//! never opened and no daemon is asked.
use super::super::deploy::Side;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::SdkValue;

/// The inspect kind.
pub const KIND: &str = "overlay_sizes";

/// The most Workspaces one request names.
const MOST: usize = 1024;

/// The overlay file sizes of the Workspaces `workspaces` names (each its
/// daemon's Store and its namespace) of Sandbox `sandbox` on machine
/// `machine`, read where its run folder is: `{ overlay_sizes: [{ store,
/// namespace, bytes }], daemon, usage, usage_reason?, workspace_usage,
/// workspace_usage_reason? }`, `bytes` null for a Workspace that has no
/// overlay file there, with what that side sees of the Sandbox's process
/// (layerfs-project#164; [`crate::status::run_folder::observed`]).
/// `workspaces` may be empty. Refusals are an inspect request's: `Busy`,
/// `Unavailable`, `NoSuchSandbox`.
pub fn overlay_sizes(
    home: &std::path::Path,
    machine: &str,
    sandbox: &str,
    workspaces: &[(String, i64)],
) -> Outcome {
    let named = workspaces.iter().map(|(store, namespace)| {
        SdkValue::map([
            ("store", SdkValue::text(store)),
            ("namespace", SdkValue::Int(*namespace)),
        ])
    });
    let request = SdkValue::map([
        ("sandbox", SdkValue::text(sandbox)),
        ("workspaces", SdkValue::List(named.collect())),
    ]);
    super::super::route::inspect::ask(home, machine, KIND, request, |side, request, _| {
        serve(side, request)
    })
}

/// One `overlay_sizes` request on `side`, the side that holds the run
/// folder.
pub fn serve(side: &Side<'_>, args: &SdkValue) -> Outcome {
    let workspaces: Vec<(String, i64)> = match args.get("workspaces") {
        Some(SdkValue::List(items)) if items.len() <= MOST => items
            .iter()
            .map(|item| match (item.get_text("store"), item.get_int("namespace")) {
                (Some(store), Some(namespace)) if namespace >= 0 => {
                    Some((store.to_owned(), namespace))
                }
                _ => None,
            })
            .collect::<Option<_>>(),
        _ => None,
    }
    .ok_or_else(|| {
        refused(
            "InvalidInput",
            format!(
                "overlay_sizes: `workspaces` is a list of at most {MOST} {{ store, namespace }} of Workspaces"
            ),
        )
    })?;
    let sandbox = args.get_text("sandbox").unwrap_or("");
    // the read: one `lstat` per Workspace, in the run folder the Sandbox's
    // record on this side names, and its environment's process
    let run = super::super::route::inspect::run_folder(side, sandbox)?;
    let (Side::Home(root) | Side::Worker(root)) = side;
    let directory = layerfs_home::disk::paths::sandbox_dir(root, sandbox);
    Ok(match crate::record::discovery::started(&directory)? {
        Some(daemon) => crate::status::run_folder::observed(&daemon, &run, &workspaces),
        None => crate::status::run_folder::sizes(&run, &workspaces),
    })
}
