//! The mount intents a forced `sandbox.remove` ends once its runtime is
//! confirmed stopped (RC-B F1, RV5 FAIL-2), and those a later call ends
//! once it has closed a gone daemon, its process stopped or proven gone
//! ([`end_reclaimed`]). The daemon it stopped owned them, so each intent
//! its Workspaces held is ended once, as that daemon's own unmount would
//! have ended it: released, or marked uncertain when the Store refuses the
//! delete. One it cannot end is a sentence of `left`. A close that ran
//! without a PostgreSQL Store URL (its machine cannot dial it) hands the
//! intents with known ids back to its caller ([`handed`]), which ends them
//! with its own URL ([`end_handed`]). Nothing else ends a mount intent:
//! `store compact` and the other GC calls settle only what the Store's
//! admission proves unowned.
use crate::record::{SandboxRecord, WorkspaceRecord};
use crate::route::machine::Host;
use layerfs_history::BranchId;
use layerfs_home::reply::outcome::shell_word;
use layerfs_protocol::sdk::SdkValue;
use layerfs_protocol::sdk::{hex, unhex};
use layerfs_protocol::StoreKind;
use layerfs_store::admin::open::args::OpenArgs;
use std::path::Path;

/// The Branch a mounted Workspace is bound to: its id, as the process that
/// mounted it holds it, or its project and name, as its Workspace record
/// keeps them.
#[derive(Clone)]
pub enum Branch {
    /// The Branch's id.
    Id(BranchId),
    /// The Branch's project and name in its Store.
    Named(String, String),
}

/// One Workspace a forced close ends: its kernel path, and its Workspace
/// id and Branch when they are known.
#[derive(Clone)]
pub struct Bound {
    /// The Workspace's kernel path.
    pub path: String,
    /// Its Workspace id and Branch; `None` when nothing records them.
    pub bound: Option<([u8; 32], Branch)>,
}

/// The Workspace id and Branch a Workspace record keeps, when both are
/// readable.
pub(crate) fn recorded_bound(record: &WorkspaceRecord) -> Option<([u8; 32], Branch)> {
    let id = unhex(record.id()?)?;
    let branch = Branch::Named(record.project()?.to_owned(), record.branch()?.to_owned());
    Some((id.try_into().ok()?, branch))
}

/// Ends, once each, the mount intents `bound` left in Store `store` by the
/// Workspaces of a daemon a later call closed (`lifecycle::serve::reclaim_daemon`):
/// its process is stopped or proven gone and its folder deleted, which
/// proves their mounts dead as a stopped Sandbox's runtime does
/// ([`end`]). A Store that cannot be opened, or an intent the Store
/// refuses, leaves its row to the Store's own admission: nothing is
/// answered here.
pub(crate) fn end_reclaimed(host: &Host, store: &str, bound: &[Bound]) {
    if bound.is_empty() {
        return;
    }
    let open = opened(host, store);
    let _ = end(open.as_ref().map_err(String::as_str), bound);
}

/// Store `store` as the side that closed a daemon opens it: the call's own
/// Store with the path it resolved, else that Store's record carried by
/// [`Host::select`], else, for a local host call that resolved no path
/// (`built_ins::forget_gone`, which runs under the home and Store locks),
/// the local SQLite Store from its record alone — never a remote PostgreSQL
/// round trip under those locks. A PostgreSQL Store this machine cannot
/// dial opens none.
fn opened(host: &Host, store: &str) -> Result<OpenArgs, String> {
    if store == host.store && host.store_path.is_none() {
        let record = layerfs_store::admin::record::store::StoreRecord::read(&host.home, store)
            .map_err(|refusal| refusal.message)?
            .ok_or_else(|| format!("no Store named {store}"))?;
        if record.kind().ok() == Some(StoreKind::Postgresql) {
            return Err(
                "PostgreSQL Store mount intents are not ended under home and Store locks"
                    .to_owned(),
            );
        }
        return OpenArgs::of_record(&host.home, store, &record).map_err(|refusal| refusal.message);
    }
    let selected = host.select(store, "").map_err(|refusal| refusal.message)?;
    let postgresql = (selected.store_record.as_ref())
        .is_some_and(|record| record.kind().ok() == Some(StoreKind::Postgresql));
    if postgresql && selected.postgresql.is_none() {
        return Err("no URL of the PostgreSQL Store this machine can dial was resolved".to_owned());
    }
    Ok(selected.open_args())
}

/// Ends, once each, the mount intents `bound` left in the Store `open`
/// names (or the reason `open` could not be made), now that their owner is
/// stopped. Opens the Store once across all entries when any has a bound
/// identity, and answers a `left` sentence for each one it could not end.
pub fn end(open: Result<&OpenArgs, &str>, bound: &[Bound]) -> Vec<SdkValue> {
    let end_all = |open: Result<&OpenArgs, &str>| {
        (bound.iter())
            .filter_map(|workspace| {
                Some(not_ended(&workspace.path, &end_one(open, workspace).err()?))
            })
            .collect()
    };
    let Ok(open) = open else {
        return end_all(open);
    };
    if !bound.iter().any(|workspace| workspace.bound.is_some()) {
        return end_all(Ok(open));
    }
    match layerfs_store::admin::open::service::with_service(open, |_| Ok(end_all(Ok(open)))) {
        Ok(left) => left,
        Err(refusal) => end_all(Err(refusal.message.as_str())),
    }
}

/// The `left` sentence of Workspace `path`'s mount intent, not ended for
/// reason `why`.
fn not_ended(path: &str, why: &str) -> SdkValue {
    SdkValue::text(format!(
        "Workspace {path}'s mount intent was not ended ({why}): `layerfs branch remove` of its \
         Branch and `layerfs store compact` are refused while it remains"
    ))
}

/// [`end`]'s one Workspace: why its intent was not ended.
fn end_one(open: Result<&OpenArgs, &str>, workspace: &Bound) -> Result<(), String> {
    let Some((id, branch)) = &workspace.bound else {
        return Err("nothing records its Workspace id".to_owned());
    };
    let open = open.map_err(str::to_owned)?;
    let branch = match branch {
        Branch::Id(branch) => *branch,
        Branch::Named(project, name) => {
            layerfs_store::data::branch::branch_named(open, project, name)
                .map_err(|refusal| refusal.message)?
        }
    };
    layerfs_store::admin::route::mount_intents::end_mount(open, branch, *id)
        .map(drop)
        .map_err(|refusal| refusal.message)
}

/// The field of a close's answer that hands its caller the mount intents
/// its side could not end for want of a PostgreSQL Store URL it can dial.
pub const HANDED: &str = "ending";

/// `bound`'s Workspaces bound by id, as a close's answer hands them to its
/// caller ([`HANDED`]): `{ path, workspace, branch }`, each id in hex.
/// Only a Workspace bound to a Branch id is handed: what records less is
/// a `left` sentence where the close runs.
pub fn handed(bound: &[Bound]) -> SdkValue {
    SdkValue::List(
        (bound.iter())
            .filter_map(|workspace| match &workspace.bound {
                Some((id, Branch::Id(branch))) => Some(SdkValue::map([
                    ("path", SdkValue::text(&workspace.path)),
                    ("workspace", SdkValue::text(hex(id))),
                    ("branch", SdkValue::text(hex(branch.as_slice()))),
                ])),
                _ => None,
            })
            .collect(),
    )
}

/// A close's `answer` for Sandbox `record` of home `home`, with each mount
/// intent its side handed back ([`HANDED`]) ended here, once, in the Store
/// opened as a Store call here opens it ([`store_of`]): each one not ended
/// is a sentence of its `left`, and the handed field goes. Any other answer
/// is returned as it is.
pub fn end_handed(home: &Path, record: &SandboxRecord, answer: SdkValue) -> SdkValue {
    let SdkValue::Map(fields) = answer else {
        return answer;
    };
    let (handed, mut fields): (Vec<_>, Vec<_>) =
        fields.into_iter().partition(|(name, _)| name == HANDED);
    let (bound, undecoded): (Vec<_>, Vec<_>) = match handed.into_iter().next() {
        Some((_, SdkValue::List(items))) => {
            (items.iter().map(taken)).partition(|workspace: &Bound| workspace.bound.is_some())
        }
        Some(_) | None => return SdkValue::Map(fields),
    };
    if bound.is_empty() && undecoded.is_empty() {
        return SdkValue::Map(fields);
    }
    let why = "the ids it was handed back do not decode";
    let mut more: Vec<_> = (undecoded.iter())
        .map(|workspace| not_ended(&workspace.path, why))
        .collect();
    if !bound.is_empty() {
        let open = match record.stores().first() {
            Some(store) => store_of(home, store),
            None => Err(format!("Sandbox {} records no daemon", record.name())),
        };
        more.extend(end(open.as_ref().map_err(String::as_str), &bound));
    }
    match fields.iter_mut().find(|(name, _)| name == "left") {
        Some((_, SdkValue::List(left))) => left.extend(more),
        _ => fields.push(("left".to_owned(), SdkValue::List(more))),
    }
    SdkValue::Map(fields)
}

/// One Workspace [`handed`] names; one whose ids do not decode is listed
/// with neither, and [`end_handed`] says they did not decode.
fn taken(item: &SdkValue) -> Bound {
    let id = |field: &str| item.get_text(field).and_then(unhex);
    let workspace = id("workspace").and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
    let branch = id("branch").and_then(|bytes| BranchId::from_slice(&bytes).ok());
    Bound {
        path: item.get_text("path").unwrap_or_default().to_owned(),
        bound: workspace.zip(branch.map(Branch::Id)),
    }
}

/// Store `store` in home `home`, opened as a Store call there opens it
/// (records layout 4: a Sandbox's daemons each serve one Store).
pub fn store_of(home: &Path, store: &str) -> Result<OpenArgs, String> {
    let record = layerfs_store::admin::record::store::StoreRecord::read(home, store)
        .map_err(|r| r.message)?
        .ok_or_else(|| format!("no Store named {store}"))?;
    OpenArgs::of_record(home, store, &record).map_err(|refusal| refusal.message)
}

/// What ends a mount intent a forced remove of Sandbox `record` could not
/// end on Store `store`: only the Store's own admission, once it can prove
/// the intent's owner gone (another boot of the kernel that ran it, for a
/// sqlite Store), and never for an intent the Store marked uncertain.
pub fn remedy(home: &Path, record: &SandboxRecord, store: &str) -> String {
    let kind = layerfs_store::admin::record::store::StoreRecord::read(home, store)
        .ok()
        .flatten()
        .and_then(|record| record.kind().ok())
        .unwrap_or(StoreKind::Sqlite);
    let store = shell_word(store);
    let adopts =
        format!("`layerfs store compact {store}` adopts it unless the Store marked it uncertain");
    let machine = record.machine();
    // a built-in machine with no record yet has the platform of its name
    let platform = layerfs_machine::record::machine::MachineRecord::read(home, machine)
        .ok()
        .flatten()
        .and_then(|found| found.platform_name().map(str::to_owned))
        .or_else(|| layerfs_home::names::built_in_platform(machine).map(str::to_owned));
    // a platform no provider holds runs Sandboxes on this computer's own kernel
    let own_os = platform
        .as_deref()
        .is_some_and(|p| !layerfs_machine::provided(p));
    match (kind, own_os, platform.as_deref()) {
        (StoreKind::Postgresql, ..) => {
            "its PostgreSQL Store is shared, so nothing can prove its owner gone and it stays"
                .to_owned()
        }
        (_, true, _) if cfg!(target_os = "macos") => {
            "nothing on this computer can prove its owner gone, so it stays".to_owned()
        }
        (_, true, _) => format!("once this computer restarts, {adopts}"),
        (_, _, Some("docker")) => {
            format!("once the kernel Docker runs on restarts, {adopts}")
        }
        _ => {
            let machine = shell_word(machine);
            format!(
                "`layerfs machine stop {machine} && layerfs machine start {machine}` restarts its \
                 kernel, after which {adopts}"
            )
        }
    }
}
