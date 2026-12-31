//! Daemon roster selection and typed Workspace operations.
use super::{super::jobs::OriginalInput, workspaces::CleanupTarget};
use crate::{JobWork, OwnerClient, OwnerError, ServiceClass};
use layerfs_overlay::Resources;
use layerfs_vfs::Route;
impl OwnerClient {
    pub fn open(
        &self,
        route: Option<Route>,
        incarnation: [u8; 32],
        base_root: [u8; 32],
    ) -> Result<Route, OwnerError> {
        if let Some(pool) = self.roster() {
            if route.is_some() {
                return Err(OwnerError::Unattempted {
                    cause: Box::new(OwnerError::InvalidAdmission),
                    input: OriginalInput::new((route, incarnation, base_root)),
                });
            }
            let client = pool
                .open(incarnation)
                .map_err(|cause| OwnerError::Unattempted {
                    cause: Box::new(cause),
                    input: OriginalInput::new((route, incarnation, base_root)),
                })?;
            // Template allocation work is already included in roster counters.
            return client.open(None, incarnation, base_root).inspect_err(|_| {
                // No route was given out: nobody can use or close it.
                let namespace = client.connection().map(|shared| shared.namespace);
                let _ = namespace.and_then(|namespace| pool.retire(namespace));
            });
        }
        let shared = self.connection()?.clone();
        let namespace = shared.namespace;
        self.call_observed(route, ServiceClass::General, None, move |db, _| {
            let route =
                Route::new(namespace, db.engine(), incarnation).map_err(OwnerError::Overlay)?;
            db.open_workspace(base_root).map_err(OwnerError::Overlay)?;
            let _ = shared.route.set(route);
            Ok(route)
        })
        .map(|(route, _)| route)
    }
    pub fn resources(&self) -> Result<Resources, OwnerError> {
        self.resources_observed().map(|(value, _)| value)
    }
    pub fn resources_observed(&self) -> Result<(Resources, JobWork), OwnerError> {
        let route = self
            .bound_route()
            .map_err(|cause| OwnerError::Unattempted {
                cause: Box::new(cause),
                input: OriginalInput::new(()),
            })?;
        self.call_observed(Some(route), ServiceClass::General, None, move |db, _| {
            db.resources().map_err(OwnerError::Overlay)
        })
    }
    /// Whether the closed Workspace's file is gone. A Retiring file whose
    /// deletion failed answers that failure; any other file is not gone.
    pub fn observe_cleanup(
        &self,
        route: Option<Route>,
        namespace: i64,
        incarnation: [u8; 32],
    ) -> Result<bool, OwnerError> {
        if let Some(pool) = self.roster() {
            return match pool.cleanup(namespace, incarnation)? {
                CleanupTarget::Client(client) => {
                    client.observe_cleanup(None, namespace, incarnation)
                }
                CleanupTarget::Gone => Ok(true),
                CleanupTarget::Queued => Ok(false),
            };
        }
        // An owner without a roster serves the file itself: it is not gone.
        self.call_observed(route, ServiceClass::General, None, move |db, _| {
            db.state().map(|_| false).map_err(OwnerError::Overlay)
        })
        .map(|(value, _)| value)
    }
}
