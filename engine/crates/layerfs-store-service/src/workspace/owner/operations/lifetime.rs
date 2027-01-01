//! Direct connection operations, each one counted short job on the calling thread.
use crate::workspace::owner::jobs::Readiness;
use crate::{OwnerClient, OwnerError, ServiceClass};
use layerfs_overlay::{BaseSource, Capture, CapturedReader, OperationOwner, OverlayError};
use layerfs_vfs::Route;
impl OwnerClient {
    pub fn acquire_operation(
        &self,
        route: Route,
        request: u64,
    ) -> Result<layerfs_overlay::OperationOwner, OwnerError> {
        self.serving(route, move |db| db.acquire_operation(request))
    }
    pub fn release_operation(&self, route: Route, owner: OperationOwner) -> Result<(), OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.release_operation(owner)
        })
    }
    pub fn acquire_captured_reader(
        &self,
        route: Route,
        capture: Capture,
        request: u64,
    ) -> Result<layerfs_overlay::CapturedReader, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.acquire_captured_reader(capture, request)
        })
    }
    /// Releases a Commit's captured reader. The reclamation it readies (the
    /// captured generation's retired rows) stays queued for `reclaim` or the
    /// next job to hand over, so it does not start before the Commit's answer.
    pub fn release_captured_reader(
        &self,
        route: Route,
        reader: CapturedReader,
    ) -> Result<(), OwnerError> {
        self.call_deferred(route, move |db| db.release_captured_reader(reader))
    }
    /// `release_operation` for a Commit: its records' cleanup is deferred as
    /// the captured reader's is.
    pub fn release_operation_deferred(
        &self,
        route: Route,
        owner: OperationOwner,
    ) -> Result<(), OwnerError> {
        self.call_deferred(route, move |db| db.release_operation(owner))
    }
    pub fn state(&self, route: Route) -> Result<layerfs_overlay::WorkspaceState, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| db.state())
    }
    /// `state` for an observation (the daemon's control Status): it leaves
    /// queued maintenance to `reclaim` or a later job. A Sandbox probes the
    /// Status of every Workspace before most calls, an unmount's included, so
    /// an observation starts no reclamation (#679).
    pub fn observe_state(
        &self,
        route: Route,
    ) -> Result<layerfs_overlay::WorkspaceState, OwnerError> {
        self.observe(route, move |db| db.state())
    }
    /// One window of the changed names the installed base does not hold yet
    /// (`Overlay::changed_names`).
    pub fn changed_names(
        &self,
        route: Route,
        after: Option<(u64, Vec<u8>)>,
        rows: usize,
    ) -> Result<Vec<layerfs_overlay::ChangedName>, OwnerError> {
        self.observe(route, move |db| {
            db.changed_names(after.as_ref().map(|(p, n)| (*p, n.as_slice())), rows)
        })
    }
    /// One window of what a Commit would take, with its paths
    /// (`Overlay::listed_changes`).
    pub fn listed_changes(
        &self,
        route: Route,
        from: Option<layerfs_overlay::ChangePosition>,
        rows: usize,
    ) -> Result<layerfs_overlay::ListedChanges, OwnerError> {
        self.observe(route, move |db| db.listed_changes(from.as_ref(), rows))
    }
    /// Follows names that an installed merge moved (`Overlay::rebind_places`).
    pub fn rebind_places(
        &self,
        route: Route,
        rebound: Vec<layerfs_overlay::Rebound>,
        last: bool,
    ) -> Result<(), OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.rebind_places(&rebound, last)
        })
    }
    /// Forgets every name after a merge that was not followed
    /// (`Overlay::forget_places`).
    pub fn forget_places(&self, route: Route) -> Result<(), OwnerError> {
        self.call(route, ServiceClass::General, None, |db| db.forget_places())
    }
    /// The serials of one window of `changed` that a changed active row
    /// overlaps (`Overlay::active_overlap`).
    pub fn active_overlap(&self, route: Route, changed: Vec<u64>) -> Result<Vec<u64>, OwnerError> {
        self.observe(route, move |db| db.active_overlap(&changed))
    }
    pub fn release_base_source(&self, route: Route, source: BaseSource) -> Result<(), OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.release_base_source(source)
        })
    }
    /// Terminal close hands over no queued maintenance: the rows go with the
    /// file, which terminal cleanup deletes as a whole.
    pub fn close(&self, route: Route) -> Result<(), OwnerError> {
        self.call_deferred(route, move |db| db.close())
    }
    pub fn capture(&self, route: Route) -> Result<layerfs_overlay::Capture, OwnerError> {
        self.call(
            route,
            ServiceClass::General,
            Some(Readiness::Capture),
            move |db| db.capture(),
        )
    }
    /// Fuses clean-state check and capture into one owner job when
    /// `expected_local_base` is `Some`. Returns `Ok(Ok((capture, attempt)))`
    /// when dirty and captured, or `Ok(Err(state))` when clean at that base.
    pub fn capture_if_dirty(
        &self,
        route: Route,
        expected_local_base: Option<[u8; 32]>,
        supplied: Option<layerfs_history::CommitAttempt>,
    ) -> Result<
        Result<
            (layerfs_overlay::Capture, layerfs_history::CommitAttempt),
            layerfs_overlay::WorkspaceState,
        >,
        OwnerError,
    > {
        let ready = expected_local_base.map_or(Readiness::Capture, Readiness::CaptureIfDirty);
        self.call(route, ServiceClass::General, Some(ready), move |db| {
            if let Some(expected) = expected_local_base {
                let state = db.state()?;
                if state.dirty_inodes == 0
                    && state.dirty_directory_entries == 0
                    && state.captured.is_none()
                    && state.consolidating.is_none()
                    && state.base_root == expected
                {
                    return Ok(Err(state));
                }
            }
            // Draw attempt only when dirty and before `db.capture()`, so a
            // failed random read leaves nothing to fold back.
            let attempt = match supplied {
                Some(attempt) => attempt,
                None => {
                    let mut bytes = [0; 16];
                    layerfs_os::random::fill(&mut bytes).map_err(|_| {
                        OverlayError::Invalid("Commit attempt: /dev/urandom read failed")
                    })?;
                    layerfs_history::CommitAttempt::from_bytes(bytes)
                }
            };
            let capture = db.capture()?;
            Ok(Ok((capture, attempt)))
        })
    }
    pub fn resolve_failed(&self, route: Route, capture: Capture) -> Result<(), OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.resolve_failed_capture(capture)
        })
    }
    pub fn namespace(
        &self,
        route: Route,
        job: Box<layerfs_vfs::NamespaceJob>,
    ) -> Result<layerfs_vfs::JobOutcome, OwnerError> {
        self.call_observed(Some(route), ServiceClass::Mutation, None, move |db, _| {
            if route.engine() != job.source().engine() {
                return Err(OwnerError::Overlay(OverlayError::Stale));
            }
            job.perform(db)
                .map_err(|cause| OwnerError::Workspace(Box::new(cause)))
        })
        .map(|(value, _)| value)
    }
    pub fn install_prepared(
        &self,
        route: Route,
        workspace: std::sync::Arc<layerfs_vfs::Workspace>,
        input: layerfs_vfs::PreparedBase,
    ) -> Result<(), OwnerError> {
        let ready = Some(Readiness::Install(input.capture()));
        self.call_observed(Some(route), ServiceClass::General, ready, move |db, _| {
            if route != workspace.route() {
                return Err(OwnerError::Install {
                    cause: Box::new(OverlayError::Stale.into()),
                    input: Box::new(input),
                });
            }
            workspace
                .install_prepared_base(db, input)
                .map_err(|(cause, input)| OwnerError::Install {
                    cause: Box::new(cause),
                    input: Box::new(input),
                })
        })
        .map(|(value, _)| value)
    }
}
