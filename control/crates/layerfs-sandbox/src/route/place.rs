//! Placement (records layout 4, D3): the daemon a mount from a Store uses
//! in the Sandbox it names, on the side that runs that Sandbox, inside the
//! one mount request (no separate operation, no window between them). A
//! Sandbox runs at most one daemon per Store (D9): the live daemon of the
//! call's Store (`host.store`) is used; else one found gone (it crashed,
//! its Workspaces with it) is reclaimed first, unless its process is not
//! proven gone (`Busy`) or a Workspace of it keeps the overlay it left
//! (`InUse`, naming it: a mount never deletes changes no Commit took);
//! with no daemon of it recorded, the start removes the folder an
//! unrecorded one left, so a Workspace record of that Store keeping
//! changes there refuses it the same way; then that Store's daemon is
//! started once in the Sandbox's environment, holding at most K
//! Workspaces. Run under the Sandbox folder's guard, which the mount holds.
use crate::lifecycle::registry::{self, SandboxState};
use crate::route::machine::Host;
use layerfs_protocol::sdk::SdkRefusal;
use std::sync::Arc;

/// The daemon of the call's Store in the Sandbox it names, started there
/// holding at most `workspaces` Workspaces when none runs; with whether
/// this placement started it. A Sandbox whose environment is gone is its
/// `NoSuchSandbox`; a daemon that does not start is its start's refusal.
pub fn place(host: &Host, workspaces: u32) -> Result<(Arc<SandboxState>, bool), SdkRefusal> {
    let env = registry::environment(host)?;
    match registry::daemon_live(host, &host.store) {
        Ok(state) => return Ok((state, false)),
        // no daemon of that Store recorded: the start removes the folder
        // of one whose record was never saved, overlays and all
        Err(refusal) if refusal.code == "NotMounted" => {
            crate::lifecycle::serve::unrecorded_daemon(host, &host.store)?;
        }
        // a daemon that crashed: its records go before another starts
        Err(gone) if gone.detail.get_bool("containerGone") => {
            crate::lifecycle::serve::reclaim_daemon(host, &host.store)?;
        }
        Err(refusal) => return Err(refusal),
    }
    let store = crate::lifecycle::serve::opened(host)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        crate::lifecycle::boot::start_daemon(host, env, store, workspaces)
            .map(|state| (state, true))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        drop((env, store, workspaces));
        Err(layerfs_home::reply::outcome::refused(
            "Unsupported",
            "a Sandbox runs on Linux (namespaces) or macOS (native)",
        ))
    }
}
