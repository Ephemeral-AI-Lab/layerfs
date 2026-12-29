//! A Windows client can close its export before deciding whether to
//! Commit. A normal release must not silently discard those edits.
use super::super::{Failure, Service};
use super::changed::{Page, ROWS};
use super::pass::Pass;
use crate::store::BoundWorkspace;

impl Service {
    /// Read outside the registry lock. While UNC is live this can only
    /// explain a refusal. Release requires closure and a fresh check of
    /// both the overlay and admission.
    pub(in crate::workspace) fn windows_dirty(
        &self,
        workspace: &BoundWorkspace,
    ) -> Result<bool, Failure> {
        let route = workspace.route();
        let binding = workspace.snapshot().map_err(Failure::Workspace)?;
        let state = self.job(route, |client, route| client.state(route))?;
        if state.captured.is_some()
            || state.consolidating.is_some()
            || state.base_root != *binding.effective_root.as_bytes()
            || workspace
                .pending_conflicts()
                .map_err(Failure::Workspace)?
                .is_some()
        {
            return Ok(true);
        }
        if state.dirty_inodes == 0 && state.dirty_directory_entries == 0 {
            return Ok(false);
        }
        // A stored overlay row can equal the base. A negative answer
        // requires all pages, including rows after a page of no-ops.
        let mut page = Page {
            from: None,
            rows: ROWS,
        };
        let mut pass = Pass::default();
        loop {
            let changes = self.changed_with(workspace, None, Some(&page), &mut pass)?;
            if changes.partial || changes.held || !changes.entries.is_empty() {
                return Ok(true);
            }
            // A live writer can extend the scan. A moving frontier
            // already rules out a clean observation.
            let end = self.job(route, |client, route| client.observe_state(route))?;
            if end.active != state.active || end.revision != state.revision {
                return Ok(true);
            }
            page.from = changes.next;
            if page.from.is_none() {
                return Ok(false);
            }
        }
    }
}
