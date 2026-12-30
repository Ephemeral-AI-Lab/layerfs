//! What a publication checks before it registers and moves main: the Commit
//! it publishes, and that main is where it may be published.
use super::{listing, resolve};
use crate::lookup::{self as args, branch_node, hex, history, invalid, node_text, refuse, root};
use crate::store::Store;
use layerfs_history::{BranchRecord, CommitId, LayerId, LayerStackRecord, NodeId};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::Arc;

/// What the checks found.
pub(super) enum Checked {
    /// `commit` may be published. `published`: main has a Layer of it.
    Publish {
        commit: CommitId,
        expected_base: Option<LayerId>,
        published: bool,
    },
    /// Main moved on, and holds the Commit as this Layer.
    Held(LayerId),
}

/// Checks the arguments of [`super::branch::publish`]. Nothing is written.
pub(super) fn check(
    store: &Arc<Store>,
    stack: &LayerStackRecord,
    branch: &BranchRecord,
    at: Option<&str>,
    expected: Option<&str>,
    force: bool,
) -> Result<Checked, SdkRefusal> {
    let commit = match at {
        Some(at) => {
            let node = resolve::commit(store, stack, at)?.node();
            let name = branch.name.as_str();
            match listing::held(store, name, branch_node(branch), node)? {
                NodeId::Commit(commit) => commit,
                NodeId::Layer(_) => {
                    return Err(invalid(format!(
                        "{at} is one of main's publications, which main already holds: --at takes a Commit of {name} (`layerfs commit list` lists them)"
                    )))
                }
            }
        }
        None => branch.head_commit.ok_or_else(|| {
            refuse(
                "NoCommit",
                format!("{} has no saved Commit to publish", branch.name.as_str()),
                SdkValue::Null,
            )
        })?,
    };
    let expected_base = match expected {
        None => None,
        Some(text) => match resolve::commit(store, stack, text)?.node() {
            NodeId::Layer(layer) => Some(layer),
            NodeId::Commit(_) => {
                return Err(invalid(
                    "expected names main's head, a publication of main, not a Branch's Commit",
                ))
            }
        },
    };
    // A caller-named base is a strict compare-and-swap: main must still be
    // the Layer the caller read. Without one, publishing is allowed while it
    // cannot drop a Layer main gained since the Branch forked: main is still
    // at the fork point, already holds this tree, or its head is this
    // Branch's own earlier publication.
    let refusal = match expected_base {
        Some(expected) if stack.head_layer != expected => {
            Some(moved_base(expected, stack.head_layer))
        }
        _ if !force && !safe_to_publish(store, stack, branch, commit)? => {
            Some(skipped(branch, branch.base_layer, stack.head_layer))
        }
        _ => None,
    };
    let published = store
        .history()
        .published_layer(branch.id, commit)
        .map_err(history)?;
    match (refusal, published) {
        // A Commit already on main answers `UpToDate`, as `add_layer` would:
        // repeating a publication after main moved on is not a stale one.
        (Some(_), Some(layer)) => Ok(Checked::Held(layer)),
        (Some(refusal), None) => Err(refusal),
        (None, published) => Ok(Checked::Publish {
            commit,
            expected_base,
            published: published.is_some(),
        }),
    }
}

/// Whether publishing `commit` cannot drop a Layer `main` gained since the
/// Branch forked: main is at the fork point, main's tree is already the
/// Commit's (`NoChanges`), or its head is this Branch's own publication and
/// the Commit contains that publication's source.
fn safe_to_publish(
    store: &Arc<Store>,
    stack: &LayerStackRecord,
    branch: &BranchRecord,
    commit: CommitId,
) -> Result<bool, SdkRefusal> {
    if stack.head_layer == branch.base_layer {
        return Ok(true);
    }
    let head = args::layer(store, stack.head_layer)?;
    let candidate = root(store, NodeId::Commit(commit))?;
    if head.root == candidate {
        return Ok(true);
    }
    if let Some(source) = head.source_commit {
        if commit == source || candidate == root(store, NodeId::Commit(source))? {
            return Ok(true);
        }
    }
    if head.stack != stack.id || head.source_branch != Some(branch.id) {
        return Ok(false);
    }
    let Some(source) = head.source_commit else {
        return Ok(false);
    };
    if source == commit {
        return Ok(true);
    }
    store
        .history()
        .is_ancestor(NodeId::Commit(source), NodeId::Commit(commit))
        .map_err(history)
}

/// A refusal for a main that is not the Layer the caller expected.
pub(super) fn moved_base(expected: LayerId, actual: LayerId) -> SdkRefusal {
    refuse(
        "HeadMoved",
        format!(
            "main is at {}, not the expected {}; read main again and publish, or pass force to overwrite",
            prefix(NodeId::Layer(actual)),
            prefix(NodeId::Layer(expected)),
        ),
        SdkValue::map([
            ("expectedBase", SdkValue::text(hex(expected.as_slice()))),
            ("actualBase", SdkValue::text(hex(actual.as_slice()))),
            ("head", SdkValue::text(hex(actual.as_slice()))),
        ]),
    )
}

/// The first 12 characters of a node's id: a prefix the calls take back.
fn prefix(node: NodeId) -> String {
    node_text(node)[..12].to_owned()
}

/// A refusal for a publication that would replace main's head with a tree
/// that does not contain it.
pub(super) fn skipped(branch: &BranchRecord, base: LayerId, head: LayerId) -> SdkRefusal {
    refuse(
        "HeadMoved",
        format!(
            "publishing {} would skip main's publication {}: its fork point is {}; merge main into {} and publish again, or pass force to overwrite",
            branch.name.as_str(),
            prefix(NodeId::Layer(head)),
            prefix(NodeId::Layer(base)),
            branch.name.as_str(),
        ),
        SdkValue::map([
            ("expectedBase", SdkValue::text(hex(base.as_slice()))),
            ("actualBase", SdkValue::text(hex(head.as_slice()))),
            ("head", SdkValue::text(hex(head.as_slice()))),
        ]),
    )
}
