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

pub(super) fn recorded_path(file: &Path, record: &WorkspaceRecord) -> String {
    record
        .path()
        .map(str::to_owned)
        .unwrap_or_else(|| file.display().to_string())
}

impl Bound {
    pub(super) fn from_record(file: &Path, record: &WorkspaceRecord) -> Self {
        Self {
            path: recorded_path(file, record),
            bound: recorded_bound(record),
        }
    }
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

enum ReclaimOpen {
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
fn opened(host: &Host, store: &str) -> ReclaimOpen {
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
    let mut left = Vec::new();
    let mut resolved = Vec::new();
    for workspace in bound {
        let Some((id, branch)) = &workspace.bound else {
            left.push(not_ended(
                &workspace.path,
                "nothing records its Workspace id",
            ));
            continue;
        };
        let branch = match branch {
            Branch::Id(branch) => *branch,
            Branch::Named(project, name) => match open {
                Ok(open) => match layerfs_store::data::branch::branch_named(open, project, name) {
                    Ok(branch) => branch,
                    Err(refusal) => {
                        left.push(not_ended(&workspace.path, &refusal.message));
                        continue;
                    }
                },
                Err(why) => {
                    left.push(not_ended(&workspace.path, why));
                    continue;
                }
            },
        };
        resolved.push((workspace.path.as_str(), branch, *id));
    }
    if resolved.is_empty() {
        return left;
    }
    let bindings = resolved
        .iter()
        .map(|(_, branch, id)| (*branch, *id))
        .collect::<Vec<_>>();
    let ended = match open {
        Ok(open) => layerfs_store::admin::route::mount_intents::discard(open, &bindings)
            .map_err(|refusal| refusal.message),
        Err(why) => Err(why.to_owned()),
    };
    if let Err(why) = ended {
        left.extend(resolved.iter().map(|(path, _, _)| not_ended(path, &why)));
    }
    left
}

/// Re-reads the caller's Workspace records and discards their exact mount
/// rows from each recorded Store. This is independent of the worker reply:
/// after a lost close reply, the caller can finish Store cleanup before its
/// home record folder goes. Absence of a row is success.
pub fn discard_home(home: &Path, record: &SandboxRecord) -> Vec<SdkValue> {
    let directory = record.dir(home);
    let records = match crate::record::discovery::workspaces(&directory) {
        Ok(records) => records,
        Err(refusal) => {
            return vec![not_ended(
                &directory.display().to_string(),
                &refusal.message,
            )];
        }
    };
    let mut by_store = std::collections::BTreeMap::<String, Vec<Bound>>::new();
    for (file, workspace) in records {
        by_store
            .entry(workspace.store().unwrap_or_default().to_owned())
            .or_default()
            .push(Bound::from_record(&file, &workspace));
    }
    let mut left = Vec::new();
    for (store, bound) in by_store {
        let open = store_of(home, &store);
        left.extend(end(open.as_ref().map_err(String::as_str), &bound));
    }
    left
}

/// The `left` sentence of Workspace `path`'s mount intent, not ended for
/// reason `why`.
fn not_ended(path: &str, why: &str) -> SdkValue {
    SdkValue::text(format!(
        "Workspace {path}'s mount intent was not ended ({why}): `layerfs branch remove` of its \
         Branch and `layerfs store compact` are refused while it remains"
    ))
}

/// The field of a close's answer that hands its caller the mount intents
/// its side could not end for want of a PostgreSQL Store URL it can dial.
pub const HANDED: &str = "ending";

/// Encodes a whole-Sandbox destroy's remaining PostgreSQL bindings. Every
/// item names its Store, so sibling Stores never share the first Store's
/// credentials or cleanup scope.
pub fn handed_destroyed(ending: &[(String, Vec<Bound>)]) -> Option<SdkValue> {
    let mut items = Vec::new();
    for (store, bound) in ending {
        for workspace in bound {
            let Some((id, branch)) = &workspace.bound else {
                continue;
            };
            let mut fields = vec![
                ("store".to_owned(), SdkValue::text(store)),
                ("path".to_owned(), SdkValue::text(&workspace.path)),
                ("workspace".to_owned(), SdkValue::text(hex(id))),
            ];
            match branch {
                Branch::Id(branch) => {
                    fields.push(("branch".to_owned(), SdkValue::text(hex(branch.as_slice()))));
                }
                Branch::Named(project, branch) => {
                    fields.push(("project".to_owned(), SdkValue::text(project)));
                    fields.push(("branch".to_owned(), SdkValue::text(branch)));
                }
            }
            items.push(SdkValue::Map(fields));
        }
    }
    (!items.is_empty()).then_some(SdkValue::List(items))
}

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
    let Some((_, SdkValue::List(items))) = handed.into_iter().next() else {
        return SdkValue::Map(fields);
    };
    if items.is_empty() {
        return SdkValue::Map(fields);
    }
    let why = "the ids it was handed back do not decode";
    let mut more = Vec::new();
    let allowed = record.stores();
    let fallback = allowed.first().cloned();
    let mut by_store = std::collections::BTreeMap::<String, Vec<Bound>>::new();
    for item in &items {
        let workspace = taken(item);
        let Some(store) = item
            .get_text("store")
            .map(str::to_owned)
            .or_else(|| fallback.clone())
            .filter(|store| allowed.iter().any(|known| known == store))
        else {
            more.push(not_ended(
                &workspace.path,
                "its Store is not recorded for this Sandbox",
            ));
            continue;
        };
        if workspace.bound.is_none() {
            more.push(not_ended(&workspace.path, why));
        } else {
            by_store.entry(store).or_default().push(workspace);
        }
    }
    for (store, bound) in by_store {
        let open = store_of(home, &store);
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
    // A named branch may itself be 32 lowercase hex characters: the
    // `project` field discriminates, so it wins over the id decoding.
    let branch = match item.get_text("project") {
        Some(project) => item
            .get_text("branch")
            .map(|branch| Branch::Named(project.to_owned(), branch.to_owned())),
        None => id("branch")
            .and_then(|bytes| BranchId::from_slice(&bytes).ok())
            .map(Branch::Id),
    };
    Bound {
        path: item.get_text("path").unwrap_or_default().to_owned(),
        bound: workspace.zip(branch),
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

/// An unmount's or a mount's `answer` for Sandbox `record` in home `home`:
/// strips any
/// [`HANDED`] field returned from a reclaimed PostgreSQL daemon and ends each
/// intent once using this home's Store record ([`store_of`]), accepting only
/// Stores that `record` owns (`record.stores()`). A Store that cannot be
/// opened (missing saved login, unreadable record), whose server does not
/// answer in time (`discard_in_time`), or an intent the Store
/// refuses is left to Store admission without refusing the call. Any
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
    let mut by_store = std::collections::BTreeMap::<String, Vec<Bound>>::new();
    for item in &items {
        let Some(store) = item
            .get_text("store")
            .filter(|name| allowed.iter().any(|known| known == name))
        else {
            continue;
        };
        let workspace = taken(item);
        if matches!(workspace.bound, Some((_, Branch::Named(..)))) {
            by_store
                .entry(store.to_owned())
                .or_default()
                .push(workspace);
        }
    }
    for (store, bound) in by_store {
        let Ok(open) = store_of(home, &store) else {
            continue;
        };
        if open.postgresql.is_none() {
            let _ = end(Ok(&open), &bound);
            continue;
        }
        let bound = bound.iter().filter_map(|workspace| match &workspace.bound {
            Some((id, Branch::Named(project, branch))) => Some((*id, &**project, &**branch)),
            _ => None,
        });
        let _ = layerfs_store::admin::route::mount_intents::discard_in_time(&open, bound);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hex_named_branch_round_trips_as_named() {
        // 32 lowercase hex characters are a valid branch name: the decoding
        // must keep it Named, not mistake it for a Branch id and discard
        // against the wrong identity.
        let name = "0123456789abcdef0123456789abcdef";
        let id = [7u8; 32];
        let ending = vec![(
            "s".to_owned(),
            vec![Bound {
                path: "/w".to_owned(),
                bound: Some((id, Branch::Named("p".to_owned(), name.to_owned()))),
            }],
        )];
        let encoded = handed_destroyed(&ending).unwrap();
        let SdkValue::List(items) = encoded else {
            panic!("not a list")
        };
        let decoded = taken(&items[0]);
        match decoded.bound {
            Some((got, Branch::Named(project, branch))) => {
                assert_eq!(got, id);
                assert_eq!(project, "p");
                assert_eq!(branch, name);
            }
            _ => panic!("a hex-named branch did not decode as Named"),
        }
    }
}
