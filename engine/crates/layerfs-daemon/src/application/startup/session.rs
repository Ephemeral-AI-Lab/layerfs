//! The Store session a Hello answers (layerfs-project#227 D11), copied from
//! facts the daemon already holds: no Store call, no retry, no settlement.
//! The startup facts are read under the Application state lock; the
//! service's own reader and custody facts are read after it is released,
//! since a reader lock can wait on a Workspace close that waits on a Store
//! read, and the state lock must never wait on Store I/O.
use super::lifecycle::{Application, State};
use crate::workspace::{Failure, Service, Success};
use layerfs_history::HistoryError;
use layerfs_protocol::daemon::{DaemonPhase, Reply, StoreSession};
use layerfs_protocol::provision::install::RefusalKind;
use layerfs_store_service::store::{BindError, CommitError, PortError};
use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// What control outcomes taught the daemon about its Store session.
#[derive(Debug, Default)]
pub(crate) struct SessionFacts {
    /// A Store call of this daemon answered `StaleStore`: the Store's
    /// history no longer matches the generation its session opened at.
    /// Kept until the daemon ends, since a session never moves to a new
    /// generation (a writer that reopens checks the one it opened at).
    stale: AtomicBool,
}
impl SessionFacts {
    /// Records what one served control outcome says about the session.
    pub(crate) fn note(&self, outcome: &Result<Success, Failure>) {
        let stale = match outcome {
            Ok(success) => success_stale(success),
            Err(failure) => failed_stale(failure),
        };
        if stale {
            self.stale.store(true, Ordering::Relaxed);
        }
    }
}

/// The Store session as far as the state lock knows it: settled, or the
/// service whose reader and custody facts decide it once the lock is gone.
pub(super) enum SessionRead {
    Known(StoreSession),
    Service(Arc<Service>),
}
impl SessionRead {
    /// The session; call it with the Application state lock released.
    pub(super) fn finish(self) -> StoreSession {
        match self {
            SessionRead::Known(session) => session,
            SessionRead::Service(service) => service.store_session(),
        }
    }
}

impl Application {
    /// The Store session this daemon has, as it knows it now. Worst first:
    /// `Stale`, then `Quarantined`, `Uncertain`, `Open`. Under the state
    /// lock; [`SessionRead::finish`] completes it after the lock.
    pub(super) fn store_session(&self, state: &State) -> SessionRead {
        let startup = &state.startup;
        match startup.phase {
            DaemonPhase::InstallPending | DaemonPhase::Installing => {
                return SessionRead::Known(StoreSession::NotOpen)
            }
            // No Store serves; an install whose outcome is unknown keeps
            // its custody, anything else failed definitely before a session.
            DaemonPhase::Retained => {
                let unknown = startup
                    .install_failure
                    .as_ref()
                    .is_some_and(|failure| failure.refusal().kind == RefusalKind::Unknown);
                return SessionRead::Known(if unknown {
                    StoreSession::Uncertain
                } else {
                    StoreSession::NotOpen
                });
            }
            DaemonPhase::ControlReady | DaemonPhase::Recovery => {}
        }
        let Some(service) = startup.service.as_ref() else {
            return SessionRead::Known(StoreSession::NotOpen);
        };
        if self.session.stale.load(Ordering::Relaxed) {
            return SessionRead::Known(StoreSession::Stale);
        }
        SessionRead::Service(Arc::clone(service))
    }
}

fn success_stale(success: &Success) -> bool {
    matches!(&success.reply, Reply::SdkRefused(refusal) if refusal.code == "StaleStore")
        || success
            .observation_failure
            .as_deref()
            .is_some_and(failed_stale)
}

/// Whether a control operation met a `StaleStore` refusal.
fn failed_stale(failure: &Failure) -> bool {
    match failure {
        Failure::History(error) => stale(error),
        Failure::Bind(refused) => match &refused.error {
            BindError::History(error) => stale(error),
            BindError::Read(cause) | BindError::Cleanup { cause, .. } => port_stale(cause),
            BindError::Content {
                provider: Some(cause),
                ..
            } => port_stale(cause),
            BindError::Owner(error) => caused_by_stale(error),
            _ => false,
        },
        Failure::Commit(failed) => match &failed.error {
            CommitError::History(error) => stale(error),
            CommitError::Workspace(error) => caused_by_stale(error),
            CommitError::Owner(error) => caused_by_stale(error),
            CommitError::Content {
                provider: Some(error),
                ..
            } => port_stale(error),
            _ => false,
        },
        Failure::Workspace(error) => caused_by_stale(error),
        Failure::Owner(error) => caused_by_stale(error),
        Failure::After {
            cause, original, ..
        } => failed_stale(cause) || success_stale(original),
        _ => false,
    }
}
fn caused_by_stale(mut error: &(dyn Error + 'static)) -> bool {
    loop {
        if error.downcast_ref::<HistoryError>().is_some_and(stale)
            || error.downcast_ref::<PortError>().is_some_and(port_stale)
            || error
                .downcast_ref::<Arc<PortError>>()
                .is_some_and(|error| port_stale(error))
        {
            return true;
        }
        let Some(cause) = error.source() else {
            return false;
        };
        error = cause;
    }
}

fn port_stale(error: &PortError) -> bool {
    matches!(error, PortError::History(error) if stale(error))
}
fn stale(error: &HistoryError) -> bool {
    matches!(error.cause(), HistoryError::StaleStore)
}
