//! The operator read model's Workspace half: this daemon's bound Workspaces,
//! copied from the registry, with one engine observation each. Asked for the
//! Workspaces alone, it reads the project first and takes only its Workspaces.
use super::super::{registry::Entry, Service};
use crate::operator::{self, WorkspaceView};
use layerfs_protocol::daemon::{Activity, MountPhase, Reply};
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
    /// `inspect.snapshot`: history from the Store, Workspaces from here. A
    /// caller that sends `history: false` gets the Workspaces alone, with no
    /// history read (layerfs-project#181); a daemon from before that option
    /// ignores it and answers the whole model, which holds the same list.
    /// That half reads the project's stack first, outside the registry lock,
    /// and observes only the Workspaces bound to it, so a caller listing
    /// every project spends one observation per Workspace, not one per
    /// project and Workspace (layerfs-project#409).
    pub(crate) fn inspect(&self, call: &SdkCall) -> Reply {
        // `None` reads the whole model, which observes every bound Workspace.
        let stack = match call.args.get("history") {
            Some(SdkValue::Bool(false)) => {
                // A poisoned registry answers before the project is read.
                if self.entries.lock().is_err() {
                    return poisoned();
                }
                match layerfs_store_service::families::args::stack(&self.store, &call.args) {
                    Ok(stack) => Some(stack.id),
                    Err(refusal) => return Reply::SdkRefused(refusal),
                }
            }
            _ => None,
        };
        let copies = match self.entries.lock() {
            Ok(entries) => entries
                .values()
                .filter_map(|entry| match entry {
                    Entry::Bound(value)
                        if stack.is_none_or(|stack| value.snapshot.branch.stack == stack) =>
                    {
                        Some((
                            value.workspace.clone(),
                            value.snapshot.clone(),
                            value.activity(),
                            value.kernel.block(),
                            value.broken(),
                            value.retirement.is_some(),
                        ))
                    }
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
                    mounted: kernel.phase == MountPhase::Ready,
                    broken,
                    directory: kernel
                        .ready
                        .filter(|_| !kernel.detached)
                        .map(|r| r.directory),
                    revision: observed.map(|s| s.revision),
                    dirty: observed.map(|s| (s.dirty_inodes, s.dirty_directory_entries)),
                    pending_merge: pending
                        || observed
                            .is_some_and(|s| s.base_root != *binding.effective_root.as_bytes()),
                    binding,
                }
            })
            .collect::<Vec<_>>();
        let answer = match stack {
            Some(stack) => operator::workspaces_for_stack(&self.store, &call.args, stack, &views),
            None => operator::snapshot(&self.store, &call.args, &views),
        };
        match answer {
            Ok(value) => Reply::Sdk(value),
            Err(refusal) => Reply::SdkRefused(refusal),
        }
    }
}
