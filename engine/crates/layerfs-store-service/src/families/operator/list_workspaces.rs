//! The read model behind `sandbox.list_workspaces({ project, since? })`: one
//! daemon's Workspaces on the project, `{ kind, version, workspaces }`, with
//! nothing of its history (layerfs-project#181). `version` is a digest of the
//! answer, so a caller polling with `since` gets `unchanged` until something it
//! shows changes: a mount, an unmount, a Workspace write, or a Commit on a
//! Branch a Workspace is mounted on.
use crate::lookup::{self as args, hex, Answer};
use crate::store::Store;
use layerfs_history::{BranchId, BranchSnapshot, CommitId, LayerStackId};
use layerfs_protocol::sdk::SdkValue;
use std::collections::btree_map::Entry;
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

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

/// This daemon's Workspaces on the project whose stack, `stack`, the caller
/// has already read. It reads, for each Branch a Workspace is mounted on, that
/// Branch's record by id (its name and current head): no Branch page, Layer
/// chain, Commit or Store statistic.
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
