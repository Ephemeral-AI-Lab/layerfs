//! Hidden original-channel access for recovery, diagnostics and external proofs.
pub use super::exchange::{Control, ControlCause, ControlFailure, ControlPhase};
pub use crate::WorkspaceApi as InternalWorkspaceApi;
pub use layerfs_project::store::install;
use layerfs_protocol::duplex::Connection;

/// Borrows the original channel without reconnecting or resetting correlation.
pub fn workspace(control: &mut Control) -> InternalWorkspaceApi<'_> {
    InternalWorkspaceApi::from_control(control)
}
/// Transfers the original terminal connection only for its fence proof.
pub fn into_connection(control: Control) -> Connection {
    control.into_connection()
}

/// Transfers a started daemon, its original channel and admitted command identity.
#[cfg(unix)]
pub fn split_provider(
    sandbox: crate::ProviderSandbox,
) -> (Box<crate::Daemon>, Control, crate::CommandIdentity) {
    (sandbox.runtime, sandbox.control, sandbox.command_identity)
}
