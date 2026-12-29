//! The read model behind `sandbox.list_workspaces({ project, since? })`.
//!
//! One answer holds the project's Branches, its newest Commits and Layers, and
//! this daemon's Workspaces on the project. `backend.store.project.get_history` is the
//! same answer with no Workspaces, read from the Store with no daemon, so a
//! reader starts no Sandbox to show history. It is not agent-facing. Commits
//! and Layers are newest first within one control record; `more` gives the
//! cursor `commit.list` continues each Branch from, and `moreLayers`
//! says older Layers were left out. `version` is a digest of the answer, so a
//! caller polling with `since` gets `unchanged` until something it shows
//! changes: a Commit, merge, publish, fork, mount, unmount or Workspace write.
//!
//! A daemon asked with `history: false` answers the Workspace half alone
//! ([`workspaces_for_stack`]): `{ kind, version, workspaces }`, for a caller
//! that polls it and shows no history (`sandbox.get`, layerfs-project#181).
use crate::history::MAIN;
use crate::lookup::{self as args, commit_value, hex, layer_value, Answer};
use crate::store::Store;
use layerfs_history::{
    BranchId, BranchSnapshot, CommitHistoryRequest, CommitId, LayerId, LayerStackId,
    MAXIMUM_PAGE_RECORDS,
};
use layerfs_protocol::sdk::SdkValue;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

/// Encoded bytes the answer may use, below one control record.
const BUDGET: usize = 56 * 1024;
/// Bytes the Layers may use.
const LAYER_BUDGET: usize = 12 * 1024;
/// Estimated bytes of one Commit value, for page sizes.
const COMMIT_COST: usize = 5400;

/// One Workspace this daemon holds, copied from its control registry.
pub struct WorkspaceView {
    pub workspace: String,
    pub namespace: i64,
    pub binding: BranchSnapshot,
    pub activity: &'static str,
    pub mounted: bool,
    /// Why the Workspace is broken, when it is (a failed kernel request
    /// stopped its FUSE mount, or its overlay failed for good).
    pub broken: Option<String>,
    pub directory: Option<String>,
    /// Changed inodes and names not yet captured, when observed.
    pub dirty: Option<(u64, u64)>,
    pub pending_merge: bool,
    pub revision: Option<i64>,
}

/// Encoded size estimate of one value.
fn cost(value: &SdkValue) -> usize {
    match value {
        SdkValue::Null | SdkValue::Bool(_) => 1,
        SdkValue::Int(_) => 9,
        SdkValue::Text(text) => text.len() + 5,
        SdkValue::Bytes(bytes) => bytes.len() + 5,
        SdkValue::List(items) => 5 + items.iter().map(cost).sum::<usize>(),
        SdkValue::Map(fields) => {
            5 + fields
                .iter()
                .map(|(name, value)| name.len() + 2 + cost(value))
                .sum::<usize>()
        }
    }
}

fn workspace_value(
    view: &WorkspaceView,
    names: &BTreeMap<BranchId, (String, Option<CommitId>)>,
) -> SdkValue {
    let binding = &view.binding;
    let (name, head) = names
        .get(&binding.branch.id)
        .map_or((None, None), |(name, head)| {
            (Some(name.clone()), Some(*head))
        });
    let mut fields = vec![
        ("workspace", SdkValue::text(view.workspace.as_str())),
        ("namespace", SdkValue::Int(view.namespace)),
        ("branch", SdkValue::opt_text(name)),
        (
            "base",
            SdkValue::opt_text(binding.branch.head_commit.map(|id| hex(id.as_slice()))),
        ),
        (
            "baseLayer",
            SdkValue::text(hex(binding.branch.base_layer.as_slice())),
        ),
        (
            "root",
            SdkValue::text(hex(binding.effective_root.as_bytes())),
        ),
        ("activity", SdkValue::text(view.activity)),
        ("mounted", SdkValue::Bool(view.mounted)),
        ("directory", SdkValue::opt_text(view.directory.clone())),
        (
            "headMovedSinceMount",
            head.map_or(SdkValue::Null, |head| {
                SdkValue::Bool(head != binding.branch.head_commit)
            }),
        ),
        (
            "dirty",
            view.dirty.map_or(SdkValue::Null, |(inodes, entries)| {
                SdkValue::map([
                    ("inodes", SdkValue::Int(inodes as i64)),
                    ("entries", SdkValue::Int(entries as i64)),
                ])
            }),
        ),
        ("pendingMerge", SdkValue::Bool(view.pending_merge)),
        (
            "revision",
            view.revision.map_or(SdkValue::Null, SdkValue::Int),
        ),
    ];
    if let Some(cause) = &view.broken {
        fields.push(("broken", SdkValue::Bool(true)));
        fields.push(("brokenCause", SdkValue::text(cause.as_str())));
    }
    SdkValue::Map(
        fields
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

/// The snapshot answer, or `unchanged` when `since` names its version.
pub fn snapshot(store: &Arc<Store>, args: &SdkValue, views: &[WorkspaceView]) -> Answer {
    let stack = super::super::args::stack(store, args)?;
    let page = store
        .history()
        .branches(
            stack.id,
            &layerfs_history::Page {
                cursor: None,
                limit: 64,
            },
        )
        .map_err(args::history)?;
    let more_branches = page.continuation.is_some();
    let branches = page
        .records
        .into_iter()
        .filter(|branch| branch.name.as_str() != MAIN)
        .collect::<Vec<_>>();
    let mut names = branches
        .iter()
        .map(|branch| {
            (
                branch.id,
                (branch.name.as_str().to_owned(), branch.head_commit),
            )
        })
        .collect::<BTreeMap<_, _>>();
    // The page is bounded, but a Workspace may be mounted on a Branch outside
    // it. Resolve just those mounted identities, so the listing does not
    // depend on how many Branches the project has. The page still reports
    // `moreBranches`; the Workspace answer needs the name and current head.
    for view in views {
        if view.binding.branch.stack != stack.id {
            continue;
        }
        let id = view.binding.branch.id;
        if names.contains_key(&id) {
            continue;
        }
        if let Some(branch) = store.history().branch(id).map_err(args::history)? {
            names.insert(id, (branch.name.as_str().to_owned(), branch.head_commit));
        }
    }
    let mut spent = 0usize;
    let mut take = |value: SdkValue| {
        spent += cost(&value);
        value
    };
    let mut branch_items = vec![take(SdkValue::map([
        ("name", SdkValue::text(MAIN)),
        ("base", SdkValue::text(hex(stack.head_layer.as_slice()))),
        ("head", SdkValue::Null),
    ]))];
    for branch in &branches {
        branch_items.push(take(SdkValue::map([
            ("name", SdkValue::text(branch.name.as_str())),
            (
                "forkedFrom",
                branch
                    .forked_from
                    .map_or(SdkValue::Null, |node| SdkValue::text(args::node_text(node))),
            ),
            ("base", SdkValue::text(hex(branch.base_layer.as_slice()))),
            (
                "head",
                SdkValue::opt_text(branch.head_commit.map(|id| hex(id.as_slice()))),
            ),
        ])));
    }
    let workspaces = views
        .iter()
        .filter(|view| view.binding.branch.stack == stack.id)
        .map(|view| take(workspace_value(view, &names)))
        .collect::<Vec<_>>();
    let mut layers = Vec::new();
    let mut layer_spent = 0usize;
    let mut next: Option<LayerId> = Some(stack.head_layer);
    while let Some(id) = next {
        let record = args::layer(store, id)?;
        let source = match record.source_branch {
            Some(branch) => match names.get(&branch) {
                Some((name, _)) => Some(name.clone()),
                None => store
                    .history()
                    .branch_any(branch)
                    .map_err(args::history)?
                    .map(|record| record.name.as_str().to_owned()),
            },
            None => None,
        };
        let value = layer_value(&record, source.as_deref());
        if layer_spent + cost(&value) > LAYER_BUDGET {
            break;
        }
        layer_spent += cost(&value);
        layers.push(value);
        next = record.parent;
    }
    let more_layers = next.is_some();
    spent += layer_spent;
    let mut commits = Vec::new();
    let mut seen = HashSet::new();
    let mut more = Vec::new();
    for branch in &branches {
        if branch.head_commit.is_none() {
            continue;
        }
        let room = BUDGET.saturating_sub(spent) / COMMIT_COST;
        if room == 0 {
            more.push((branch.name.as_str().to_owned(), SdkValue::Null));
            continue;
        }
        let page = store
            .history()
            .commit_history(&CommitHistoryRequest {
                branch: branch.id,
                start: None,
                cursor: None,
                limit: room.min(usize::from(MAXIMUM_PAGE_RECORDS)) as u16,
            })
            .map_err(args::history)?;
        for record in &page.records {
            if seen.insert(record.id) {
                let name = record
                    .meta
                    .branch
                    .and_then(|id| names.get(&id))
                    .map(|n| n.0.as_str());
                let value = commit_value(record, name);
                if spent + cost(&value) > BUDGET {
                    more.push((branch.name.as_str().to_owned(), SdkValue::Null));
                    break;
                }
                spent += cost(&value);
                commits.push(value);
            }
        }
        if let Some(cursor) = page.continuation.as_deref() {
            more.push((branch.name.as_str().to_owned(), SdkValue::text(hex(cursor))));
        }
    }
    let body = vec![
        (
            "store".to_owned(),
            SdkValue::map([("stats", super::storage::stats(store)?)]),
        ),
        ("project".to_owned(), SdkValue::text(stack.name.as_str())),
        ("branches".to_owned(), SdkValue::List(branch_items)),
        ("moreBranches".to_owned(), SdkValue::Bool(more_branches)),
        ("commits".to_owned(), SdkValue::List(commits)),
        ("more".to_owned(), SdkValue::Map(more)),
        ("layers".to_owned(), SdkValue::List(layers)),
        ("moreLayers".to_owned(), SdkValue::Bool(more_layers)),
        ("workspaces".to_owned(), SdkValue::List(workspaces)),
    ];
    Ok(versioned(args, body))
}

/// The Workspace half alone, for a caller that asked with `history: false`
/// and has already read the project's stack, `stack`: this daemon's
/// Workspaces on it, each exactly as [`snapshot`] lists it. It reads, for
/// each Branch a Workspace is mounted on, that Branch's record by id (its
/// name and current head): no Branch page, Layer chain, Commit or Store
/// statistic. `version` is a digest of the Workspaces alone.
pub fn workspaces_for_stack(
    store: &Arc<Store>,
    args: &SdkValue,
    stack: LayerStackId,
    views: &[WorkspaceView],
) -> Answer {
    let mut names = BTreeMap::new();
    let mut items = Vec::new();
    for view in views {
        let id = view.binding.branch.id;
        if view.binding.branch.stack != stack {
            continue;
        }
        if let Entry::Vacant(unread) = names.entry(id) {
            if let Some(branch) = store.history().branch(id).map_err(args::history)? {
                unread.insert((branch.name.as_str().to_owned(), branch.head_commit));
            }
        }
        items.push(workspace_value(view, &names));
    }
    let body = vec![("workspaces".to_owned(), SdkValue::List(items))];
    Ok(versioned(args, body))
}

/// `body` under its `kind` and `version` (a digest of it), or `unchanged`
/// when `since` names that version.
fn versioned(args: &SdkValue, body: Vec<(String, SdkValue)>) -> SdkValue {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    let version = format!("{:016x}", hasher.finish());
    if args.get_text("since") == Some(version.as_str()) {
        return SdkValue::map([
            ("kind", SdkValue::text("unchanged")),
            ("version", SdkValue::Text(version)),
        ]);
    }
    let mut fields = vec![
        ("kind".to_owned(), SdkValue::text("ok")),
        ("version".to_owned(), SdkValue::Text(version)),
    ];
    fields.extend(body);
    SdkValue::Map(fields)
}
