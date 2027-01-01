//! The operator read model's Workspace half: this daemon's bound Workspaces,
//! copied from the registry, with one engine observation each. It reads the
//! project first and takes only its Workspaces.
use super::super::{registry::Entry, Service};
use crate::operator::{self, WorkspaceView};
use layerfs_protocol::daemon::{Activity, Reply};
use layerfs_protocol::sdk::{SdkCall, SdkRefusal, SdkValue};

pub(super) fn activity(value: Activity) -> &'static str {
    match value {
        Activity::Idle => "idle",
        Activity::Committing => "committing",
        Activity::Closing => "closing",
        Activity::Uncertain => "uncertain",
        Activity::LocalFailure => "failed",
        Activity::Attaching => "attaching",
    }
}

/// The reply of a control registry that a panic poisoned.
fn poisoned() -> Reply {
    Reply::SdkRefused(SdkRefusal {
        code: "Failed".to_owned(),
        message: "control registry poisoned".to_owned(),
        detail: SdkValue::Null,
    })
}

impl Service {
    /// `sandbox.list_workspaces`: this daemon's Workspaces on one project,
    /// with no history read (layerfs-project#181). It reads the project's
    /// stack first, outside the registry lock, and observes only the
    /// Workspaces bound to it, so a caller listing every project spends one
    /// observation per Workspace, not one per project and Workspace
    /// (layerfs-project#409).
    pub(crate) fn inspect(&self, call: &SdkCall) -> Reply {
        // A poisoned registry answers before the project is read.
        if self.entries.lock().is_err() {
            return poisoned();
        }
        let stack = match layerfs_store_service::families::args::stack(&self.store, &call.args) {
            Ok(stack) => stack.id,
            Err(refusal) => return Reply::SdkRefused(refusal),
        };
        let copies = match self.entries.lock() {
            Ok(entries) => entries
                .values()
                .filter_map(|entry| match entry {
                    Entry::Bound(value) if value.snapshot.branch.stack == stack => Some((
                        value.workspace.clone(),
                        value.snapshot.clone(),
                        value.activity(),
                        value.mount_status(),
                        value.broken(),
                        value.retirement.is_some(),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            Err(_) => return poisoned(),
        };
        let views = copies
            .into_iter()
            .map(|(workspace, binding, state, kernel, broken, retired)| {
                let route = workspace.route();
                // Keep retiring generations visible without waiting on their
                // overlay owner or a Commit that still owns the merge state.
                let (observed, pending) = if retired {
                    (None, false)
                } else {
                    let observed = self
                        .job(route, |client, route| client.observe_state(route))
                        .ok();
                    (observed, matches!(workspace.has_pending_merge(), Ok(true)))
                };
                WorkspaceView {
                    workspace: layerfs_store_service::lookup::hex(&workspace.identity().to_bytes()),
                    namespace: route.namespace(),
                    activity: activity(state),
                    mounted: kernel.mounted,
                    broken,
                    directory: kernel
                        .ready
                        .filter(|_| !kernel.detached)
                        .map(|r| r.directory),
                    revision: observed.map(|s| s.revision),
                    dirty: observed.map(|s| s.uncommitted()),
                    pending_merge: pending
                        || observed
                            .is_some_and(|s| s.base_root != *binding.effective_root.as_bytes()),
                    binding,
                }
            })
            .collect::<Vec<_>>();
        match operator::workspaces_for_stack(&self.store, &call.args, stack, &views) {
            Ok(value) => Reply::Sdk(value),
            Err(refusal) => Reply::SdkRefused(refusal),
        }
    }
}
