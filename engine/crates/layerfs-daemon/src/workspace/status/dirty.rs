//! Uncommitted changes that refuse an Unmount without `discard`.
//!
//! A Workspace is dirty when its overlay holds a change a Commit would keep,
//! a capture is still in flight or folding back after a failed Commit or was
//! taken while the check read, or its local base differs from the history
//! binding (an unpublished conflicted merge). The changes are those
//! `workspace status` lists, read
//! page by page (`changed`), so a row that is no change neither refuses the
//! Unmount nor marks the report truncated, however many such rows there are:
//! the rows are read to the end, or to more than [`PATHS`] changes. At most
//! [`PATHS`] paths are named; the report says when some are not. The check
//! is an observation before terminal admission, so a write that lands after
//! it is closed with the Workspace.
use super::super::{registry::bound, Failure, Service};
use super::changed::Page;
use super::pass::Pass;
use layerfs_protocol::daemon::{DirtyReport, WorkspaceToken};
use std::collections::BTreeSet;

/// Paths one report names.
const PATHS: usize = 256;
/// Overlay rows one page of the check reads: as many changes prove that the
/// report cannot name them all.
const ROWS: usize = PATHS + 1;

impl Service {
    /// The uncommitted changes of one bound Workspace, or `None` when clean.
    pub(crate) fn dirty(&self, token: WorkspaceToken) -> Result<Option<DirtyReport>, Failure> {
        let workspace = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            bound(&entries, token)?.workspace.clone()
        };
        let route = workspace.route();
        let binding = workspace.snapshot().map_err(Failure::Workspace)?;
        let state = self.job(route, |client, route| client.state(route))?;
        let pending = workspace.pending_conflicts().map_err(Failure::Workspace)?;
        let moved = state.base_root != *binding.effective_root.as_bytes();
        // An in-flight capture (`captured`) or a failed Commit's capture being
        // folded back (`consolidating`) holds changes the active counts no
        // longer show, as Commit's own up-to-date check knows (#679 review).
        let kept =
            state.captured.is_some() || state.consolidating.is_some() || moved || pending.is_some();
        if state.dirty_inodes == 0 && state.dirty_directory_entries == 0 && !kept {
            return Ok(None);
        }
        let mut paths = BTreeSet::new();
        let mut pass = Pass::default();
        let mut elsewhere = false;
        // The rows of a capture, in flight or folding back, move while they
        // are read.
        let mut truncated = state.captured.is_some() || state.consolidating.is_some();
        let mut page = Page {
            from: None,
            rows: ROWS,
        };
        loop {
            let found = self.changed_with(&workspace, None, Some(&page), &mut pass)?;
            truncated |= found.partial;
            elsewhere |= found.elsewhere;
            paths.extend(found.entries.into_iter().map(|(path, ..)| path));
            page.from = found.next;
            if page.from.is_none() || paths.len() > PATHS {
                break;
            }
        }
        // An inode left to a changed name that no page showed was renamed
        // while the rows were read: it is a change all the same. And a Commit
        // that captured since may have left a merge that conflicted as the
        // local base, in no row: the reads then prove no Workspace clean.
        truncated |= elsewhere && paths.is_empty();
        let end = self.job(route, |client, route| client.observe_state(route))?;
        truncated |= end.active != state.active;
        if paths.is_empty() && !truncated && !kept {
            return Ok(None);
        }
        paths.extend(pending.iter().flatten().cloned());
        truncated |= paths.len() > PATHS;
        Ok(Some(DirtyReport {
            token,
            paths: paths.into_iter().take(PATHS).collect(),
            inodes: state.dirty_inodes,
            entries: state.dirty_directory_entries,
            pending_merge: pending.is_some() || moved,
            truncated,
        }))
    }
}
