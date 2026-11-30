//! What `sandbox.get` reads of a Sandbox's run folder (layerfs-project#178),
//! on the side that has the folder: the home on `native`, a machine's worker
//! root otherwise (also for a Sandbox whose daemon the home reaches
//! directly, #535 G4, whose records are in the home but whose run folder is
//! in its machine).
//!
//! One read per Sandbox ([`read`]) answers one map,
//! `{ overlay_sizes: [{ namespace, bytes }], daemon, usage, usage_reason?,
//! workspace_usage, workspace_usage_reason? }`.
//! [`merged`] puts the sizes on the listed Workspaces as `overlay_bytes`,
//! each Workspace's cgroup usage on it as `usage` (with `usage_reason`),
//! and the daemon process fields (layerfs-project#164) on the listing
//! itself, where `sandbox.get` takes them. Another datum of the same
//! folder is one more field of that map, read in the same call. Everything is
//! found by path: no lock, no lease, no daemon, and no file is opened (an
//! overlay database least of all: closing a descriptor on it would drop
//! its owner's locks).
use crate::record::DaemonRecord;
use crate::status::stats;
use layerfs_home::disk::with_field;
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

/// The daemon Store and namespace of each Workspace `listed` holds (a
/// `sandbox.list_workspaces` answer, whose items name their daemon's
/// `store`): together they name its overlay file, `daemon/<store>/overlay/
/// <namespace>.sqlite` in the run folder (records layout 4; two daemons
/// number their namespaces apart).
pub fn sized(listed: &SdkValue) -> Vec<(String, i64)> {
    match listed.get("workspaces") {
        Some(SdkValue::List(items)) => (items.iter())
            .filter_map(|item| {
                Some((
                    item.get_text("store")?.to_owned(),
                    item.get_int("namespace")?,
                ))
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// One read of the run folders of the Sandbox recorded in `directory` (its
/// record folder on this side), for the Workspaces `listed` holds: each
/// one's overlay file is in the folder of its Store's daemon (records
/// layout 4), which its Workspace record names, so each size is keyed by
/// the Workspace's `path` as well as its `namespace` (two Stores' daemons
/// number their namespaces apart). The process fields are the
/// environment's. `None` when this side has no run folder for it: its
/// record names none (the home's record of a Sandbox it reaches directly)
/// or is not read.
pub fn read(directory: &Path, listed: &SdkValue) -> Option<SdkValue> {
    let environment = crate::record::discovery::started(directory).ok()??;
    let records = crate::record::discovery::workspaces(directory).ok()?;
    let items = match listed.get("workspaces") {
        Some(SdkValue::List(items)) => items.as_slice(),
        _ => &[],
    };
    let size = |item: &SdkValue| {
        let (path, namespace) = (item.get_text("path")?, item.get_int("namespace")?);
        let (_, record) = (records.iter()).find(|(_, record)| record.path() == Some(path))?;
        let store = record.store()?;
        let daemon = crate::record::discovery::daemon_record(directory, store).ok()??;
        let bytes = overlay_bytes(Path::new(daemon.directory()?), namespace);
        Some(SdkValue::map([
            ("namespace", SdkValue::Int(namespace)),
            ("path", SdkValue::text(path)),
            ("bytes", bytes),
        ]))
    };
    let sizes = SdkValue::List(items.iter().filter_map(size).collect());
    let mut fields = vec![("overlay_sizes".to_owned(), sizes)];
    fields.extend(stats::observed(&environment));
    fields.extend(stats::workspaces(
        &environment,
        Path::new(stats::CGROUP_ROOT),
    ));
    Some(SdkValue::Map(fields))
}

/// The whole read of the Sandbox `daemon` records (its environment),
/// whose run folder is `run`: [`sizes`], and what this kernel says of the
/// daemon process ([`process::observed`]: `daemon`, `usage` and, when that
/// is null, `usage_reason`; layerfs-project#164), and what its Workspaces'
/// groups have used ([`process::workspaces`]). Also what the inspect kind
/// `overlay_sizes` answers.
pub(crate) fn observed(
    daemon: &DaemonRecord,
    run: &Path,
    workspaces: &[(String, i64)],
) -> SdkValue {
    let mut fields = match sizes(run, workspaces) {
        SdkValue::Map(fields) => fields,
        _ => Vec::new(),
    };
    fields.extend(stats::observed(daemon));
    fields.extend(stats::workspaces(daemon, Path::new(stats::CGROUP_ROOT)));
    SdkValue::Map(fields)
}

/// What a caller puts in place of a read the side with the run folder did
/// not answer: no sizes, and the daemon process not observed.
pub fn not_observed() -> SdkValue {
    SdkValue::Map(stats::not_observed())
}

/// The daemon process fields a listing answer holds ([`merged`] put them
/// there): none from a side whose build has none.
pub fn process_of(listed: &SdkValue) -> Vec<(String, SdkValue)> {
    (stats::FIELDS.iter())
        .filter_map(|field| Some(((*field).to_owned(), listed.get(field)?.clone())))
        .collect()
}

/// The read of run folder `run` itself: `{ overlay_sizes: [{ store,
/// namespace, bytes }] }`, one entry for each of `workspaces` (a daemon's
/// Store and a namespace), sized in that daemon's folder `daemon/<store>`
/// of the run folder (records layout 4), its `bytes` null when that
/// Workspace has no overlay file there or the Store is not a Store name.
pub(crate) fn sizes(run: &Path, workspaces: &[(String, i64)]) -> SdkValue {
    let sizes = workspaces.iter().map(|(store, namespace)| {
        let named = layerfs_home::names::StoreName::parse(store).is_ok();
        let folder = run.join("daemon").join(store);
        SdkValue::map([
            ("store", SdkValue::text(store)),
            ("namespace", SdkValue::Int(*namespace)),
            (
                "bytes",
                match named {
                    true => overlay_bytes(&folder, *namespace),
                    false => SdkValue::Null,
                },
            ),
        ])
    });
    SdkValue::map([("overlay_sizes", SdkValue::List(sizes.collect()))])
}

/// The size of `<run folder>/overlay/<namespace>.sqlite`, from its `lstat`
/// alone; null when it is not a file there. The file grows until its
/// Workspace is unmounted (the overlay is never vacuumed), so this is a
/// high-water mark that includes the template's size.
fn overlay_bytes(run: &Path, namespace: i64) -> SdkValue {
    let file = run.join("overlay").join(format!("{namespace}.sqlite"));
    match std::fs::symlink_metadata(file) {
        Ok(found) if found.is_file() => {
            i64::try_from(found.len()).map_or(SdkValue::Null, SdkValue::Int)
        }
        _ => SdkValue::Null,
    }
}

/// `listed` with each Workspace's `overlay_bytes` from `read`, what the
/// side that has the run folder answered ([`read`]): null for a Workspace
/// it gave no size for, and for every Workspace when it did not answer
/// (`None`). The daemon process fields `read` holds (`daemon`, `usage`,
/// `usage_reason`) become fields of the listing; a `read` without them
/// adds none.
///
/// Each Workspace also gets `usage`, what its own cgroup has used, in the
/// shape of the Sandbox's (`{ cpu_usec, memory_current, memory_peak,
/// memory_file, pids, oom_kills }`), with `usage_reason` when it or one of
/// its values is null ([`workspace_usage`]).
pub fn merged(listed: SdkValue, read: Option<&SdkValue>) -> SdkValue {
    let sizes = match read.and_then(|read| read.get("overlay_sizes")) {
        Some(SdkValue::List(sizes)) => sizes.as_slice(),
        _ => &[],
    };
    // by path when the size names one ([`read`]), else by its daemon's
    // Store and namespace ([`sizes`])
    let bytes_of = |item: &SdkValue| {
        let namespace = item.get_int("namespace");
        let (path, store) = (item.get_text("path"), item.get_text("store"));
        (sizes.iter())
            .find(|size| match size.get_text("path") {
                Some(sized) => path == Some(sized),
                None => {
                    namespace.is_some()
                        && size.get_int("namespace") == namespace
                        && size.get_text("store") == store
                }
            })
            .and_then(|size| size.get("bytes").cloned())
            .unwrap_or_default()
    };
    let SdkValue::Map(fields) = listed else {
        return listed;
    };
    let sized = |item: SdkValue| {
        let bytes = bytes_of(&item);
        let (usage, reason) = workspace_usage(read, item.get_text("workspace"));
        let reason = reason.map(SdkValue::text);
        let item = with_field(item, "overlay_bytes", bytes);
        let item = with_field(item, "usage", usage);
        match reason {
            Some(reason) => with_field(item, "usage_reason", reason),
            None => item,
        }
    };
    let merged = SdkValue::Map(
        (fields.into_iter())
            .map(|(field, value)| match (field.as_str(), value) {
                ("workspaces", SdkValue::List(items)) => (
                    field,
                    SdkValue::List(items.into_iter().map(sized).collect()),
                ),
                (_, value) => (field, value),
            })
            .collect(),
    );
    let seen = read.map(process_of).unwrap_or_default();
    (seen.into_iter()).fold(merged, |merged, (field, value)| {
        with_field(merged, &field, value)
    })
}

/// The `usage` of the Workspace with daemon id `workspace` that `read`
/// holds ([`process::workspaces`]), with its `usage_reason`: its group's,
/// or null with [`process::NO_COMMAND`] when the Sandbox's group has none
/// for it, or null with the Sandbox's `workspace_usage_reason` when no
/// Workspace of it has a group (`host_process`, `no_cgroup`, ...). Null
/// with [`process::NOT_OBSERVED`] when the side that runs the Sandbox did
/// not answer (`None`) or answered without these fields.
pub fn workspace_usage<'a>(
    read: Option<&'a SdkValue>,
    workspace: Option<&str>,
) -> (SdkValue, Option<&'a str>) {
    let Some(read) = read else {
        return (SdkValue::Null, Some(stats::NOT_OBSERVED));
    };
    match read.get("workspace_usage") {
        Some(SdkValue::List(groups)) => (groups.iter())
            .find(|group| workspace.is_some() && group.get_text("workspace") == workspace)
            .map_or((SdkValue::Null, Some(stats::NO_COMMAND)), |group| {
                let usage = group.get("usage").cloned().unwrap_or_default();
                (usage, group.get_text("usage_reason"))
            }),
        _ => (
            SdkValue::Null,
            Some((read.get_text("workspace_usage_reason")).unwrap_or(stats::NOT_OBSERVED)),
        ),
    }
}
