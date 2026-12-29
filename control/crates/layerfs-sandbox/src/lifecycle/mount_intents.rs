//! The mount intents a forced `sandbox.remove` ends once its runtime is
//! confirmed stopped (RC-B F1, RV5 FAIL-2), and those a later call ends
//! once it has closed a gone daemon, its process stopped or proven gone
//! ([`end_reclaimed`]). The daemon it stopped owned them, so each intent
//! its Workspaces held is ended once, as that daemon's own unmount would
//! have ended it: released, or marked uncertain when the Store refuses the
//! delete. One it cannot end is a sentence of `left`. A close that ran
//! without a PostgreSQL Store URL (its machine cannot dial it) hands the
//! intents with known ids back to its caller ([`handed`]), which ends them
//! with its own URL ([`end_handed`]); an unmount that reclaims a gone
//! PostgreSQL daemon without a URL hands its named intents back the same way
//! ([`handed_reclaimed`], [`end_reclaimed_handed`]). Nothing else ends a mount intent:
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
/// ([`end`]). When `store` is a PostgreSQL Store and this side carries no
/// resolved URL for it (such as `Op::Unmount`, whose `store_url` is
/// `Unused`), returns `bound` so the caller can end them with its own Store
/// record ([`handed_reclaimed`], [`end_reclaimed_handed`]). A Store that
/// cannot be opened, or an intent the Store refuses, leaves its row to the
/// Store's own admission.
pub(crate) fn end_reclaimed(host: &Host, store: &str, bound: &[Bound]) -> Vec<Bound> {
    if bound.is_empty() {
        return Vec::new();
    }
    match opened(host, store) {
        ReclaimOpen::Open(open) => {
            let _ = end(Ok(&open), bound);
            Vec::new()
        }
        ReclaimOpen::HandBack => bound.to_vec(),
        ReclaimOpen::Skip => Vec::new(),
    }
}

pub(crate) enum ReclaimOpen {
    Open(OpenArgs),
    HandBack,
    Skip,
}

/// How the side that closed a daemon opens Store `store`: the call's own
/// Store with the path it resolved, else that Store's record carried by
/// [`Host::select`], else, for a local host call that resolved no path
/// (`built_ins::forget_gone` under the home and Store locks), the local
/// SQLite Store from its record alone —
/// never a remote PostgreSQL round trip here. Any PostgreSQL Store with no
/// resolved URL returns `HandBack` (`reclaim_daemon` discards it so
/// `forget_gone` does no PostgreSQL I/O under locks, while
/// `reclaim_daemon_handed` returns it for caller-side cleanup).
pub(crate) fn opened(host: &Host, store: &str) -> ReclaimOpen {
    if store == host.store && host.store_path.is_none() {
        let Ok(Some(record)) =
            layerfs_store::admin::record::store::StoreRecord::read(&host.home, store)
        else {
            return ReclaimOpen::Skip;
        };
        if record.kind().ok() == Some(StoreKind::Postgresql) {
            return ReclaimOpen::HandBack;
        }
        return match OpenArgs::of_record(&host.home, store, &record) {
            Ok(open) => ReclaimOpen::Open(open),
            Err(_) => ReclaimOpen::Skip,
        };
    }
    let Ok(selected) = host.select(store, "") else {
        return ReclaimOpen::Skip;
    };
    let postgresql = (selected.store_record.as_ref())
        .is_some_and(|record| record.kind().ok() == Some(StoreKind::Postgresql));
    if postgresql && selected.postgresql.is_none() {
        return ReclaimOpen::HandBack;
    }
    ReclaimOpen::Open(selected.open_args())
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
    // the Store opened once for them all: once they ran, their own answer
    // stands, even when the Store's close after them fails (a failed open
    // ends none, and says why for each)
    let mut left = None;
    let opened = layerfs_store::admin::open::service::with_service(open, |_| {
        left = Some(end_all(Ok(open)));
        Ok(())
    });
    match (left, opened) {
        (Some(left), _) => left,
        (None, Err(refusal)) => end_all(Err(refusal.message.as_str())),
        (None, Ok(())) => Vec::new(),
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

/// Encodes reclaimed Workspaces' mount intents for Store `store` as a
/// [`HANDED`] list when the executing side had no PostgreSQL Store URL
/// (`Op::Unmount`, where `store_url` is `Unused`). Returns `None` when
/// `bound` carries no named binding.
pub fn handed_reclaimed(store: &str, bound: &[Bound]) -> Option<SdkValue> {
    let items: Vec<SdkValue> = (bound.iter())
        .filter_map(|workspace| match &workspace.bound {
            Some((id, Branch::Named(project, branch))) => Some(SdkValue::map([
                ("store", SdkValue::text(store)),
                ("path", SdkValue::text(&workspace.path)),
                ("workspace", SdkValue::text(hex(id))),
                ("project", SdkValue::text(project)),
                ("branch", SdkValue::text(branch)),
            ])),
            _ => None,
        })
        .collect();
    (!items.is_empty()).then_some(SdkValue::List(items))
}

/// An unmount's `answer` for Sandbox `record` in home `home`: strips any
/// [`HANDED`] field returned from a reclaimed PostgreSQL daemon and ends each
/// intent once using this home's Store record ([`store_of`]), accepting only
/// Stores that `record` owns (`record.stores()`). A Store that cannot be
/// opened (missing saved login, unreadable record) or an intent the Store
/// refuses is left to Store admission without refusing the unmount. Any
/// other answer is returned as it is.
pub fn end_reclaimed_handed(home: &Path, record: &SandboxRecord, answer: SdkValue) -> SdkValue {
    let SdkValue::Map(fields) = answer else {
        return answer;
    };
    let (handed, fields): (Vec<_>, Vec<_>) =
        fields.into_iter().partition(|(name, _)| name == HANDED);
    let Some((_, SdkValue::List(items))) = handed.into_iter().next() else {
        return SdkValue::Map(fields);
    };
    let allowed = record.stores();
    let mut by_store: std::collections::BTreeMap<String, Vec<Bound>> =
        std::collections::BTreeMap::new();
    for item in &items {
        let Some(store) = item
            .get_text("store")
            .filter(|name| allowed.iter().any(|known| known == name))
        else {
            continue;
        };
        let Some(id) = item
            .get_text("workspace")
            .and_then(unhex)
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        else {
            continue;
        };
        let (Some(project), Some(branch)) = (item.get_text("project"), item.get_text("branch"))
        else {
            continue;
        };
        by_store.entry(store.to_owned()).or_default().push(Bound {
            path: item.get_text("path").unwrap_or_default().to_owned(),
            bound: Some((id, Branch::Named(project.to_owned(), branch.to_owned()))),
        });
    }
    for (store, bound) in by_store {
        if let Ok(open) = store_of(home, &store) {
            let _ = end(Ok(&open), &bound);
        }
    }
    SdkValue::Map(fields)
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

/// One Workspace binding a removal path hands to [`discard`]: the Store its
/// mount intent lives in, and its path, id and Branch as [`Bound`].
pub struct Binding {
    /// The Store the mount intent lives in.
    pub store: String,
    /// The Workspace's path, id and Branch.
    pub bound: Bound,
}

/// What [`discard`] could not end, and what it hands back.
pub struct Discarded {
    /// Sentences for rows this side could not end.
    pub left: Vec<SdkValue>,
    /// Rows a PostgreSQL Store this side cannot dial, in the [`HANDED`]
    /// field's shape, for the caller's Store side to end.
    pub handed: Option<SdkValue>,
}

/// The mount intents of `bindings`, discarded once each, grouped by Store so
/// one Store opens once across its bindings (#1750). Each intent [`end`]
/// could not end is a `left` sentence; each one whose Store this side cannot
/// dial comes back in the [`HANDED`] field's shape for the caller's Store
/// side to end. This is the grouping and dispatch layer the removal paths
/// share, moved out of the hand-written loop a forced close already wrote.
pub fn discard(host: &Host, bindings: &[Binding]) -> Discarded {
    let mut groups: std::collections::BTreeMap<String, Vec<Bound>> = Default::default();
    for binding in bindings {
        groups
            .entry(binding.store.clone())
            .or_default()
            .push(binding.bound.clone());
    }
    let mut left = Vec::new();
    let mut handed_back = Vec::new();
    for (store, of_store) in groups {
        match opened(host, &store) {
            ReclaimOpen::Open(open) => left.extend(end(Ok(&open), &of_store)),
            ReclaimOpen::HandBack => handed_back.extend(of_store),
            ReclaimOpen::Skip => {}
        }
    }
    Discarded {
        left,
        handed: (!handed_back.is_empty()).then(|| handed(&handed_back)),
    }
}
