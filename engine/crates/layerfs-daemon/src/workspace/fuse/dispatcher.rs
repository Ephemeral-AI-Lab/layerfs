//! Per-mount kernel serving configuration, and the exact owners an entry keeps.
use super::super::kernel::KernelConfig;
use layerfs_fuse::{
    session::{KernelSession, SessionObserver},
    DispatchError, MountRequests,
};
use layerfs_overlay::KernelMount;
use layerfs_protocol::daemon::{MountReceipt, ReadyMount, WorkspaceToken};
use layerfs_protocol::provision::daemon_setup::KernelRoute;
use std::fmt;

/// Kernel serving for every mount of this daemon; each mount has its own receive loops.
pub struct KernelServing {
    /// What every mount of this daemon attaches with.
    pub(super) config: KernelConfig,
}
impl KernelServing {
    /// Assembles the serving configuration; no thread starts here. A mount
    /// starts its own receive loops when it attaches. No mount, device or
    /// kernel effect.
    pub fn start(config: KernelConfig) -> Result<Self, std::io::Error> {
        Ok(Self { config })
    }
    pub(super) fn register(&self, mount: KernelMount) -> Result<MountRequests, DispatchError> {
        Ok(MountRequests::new(mount))
    }
    pub fn config(&self) -> &KernelConfig {
        &self.config
    }
}
impl fmt::Debug for KernelServing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KernelServing")
            .field("config", &self.config)
            .finish()
    }
}
/// The receipt and observer remain in the registry for the life of this
/// mount. Detach takes just the session and returns it on refusal.
pub(crate) struct Attached {
    pub session: Option<KernelSession>,
    pub ready: Option<ReadyMount>,
    pub observer: SessionObserver,
}
impl Attached {
    pub(super) fn new(session: KernelSession, ready: Option<ReadyMount>) -> Self {
        Self {
            observer: session.observer(),
            session: Some(session),
            ready,
        }
    }
}
/// Built only from a serving session: negotiation and mount entry are present.
pub(super) fn ready(
    token: WorkspaceToken,
    directory: String,
    session: &KernelSession,
    mounting: layerfs_fuse::mount::Mounting,
) -> Option<ReadyMount> {
    let negotiation = session.negotiation()?;
    let entry = session.entry()?;
    let facts = session.facts();
    let (abi_major, abi_minor) = negotiation.abi_version();
    Some(ReadyMount {
        token,
        directory,
        receipt: MountReceipt {
            route: match mounting {
                layerfs_fuse::mount::Mounting::Direct => KernelRoute::Fuse,
                layerfs_fuse::mount::Mounting::User => KernelRoute::FuseUser,
            },
            mount: facts.mount.owner_id(),
            root: facts.mount.root_serial(),
            mount_id: entry.id,
            device_major: entry.device.0,
            device_minor: entry.device.1,
            abi_major,
            abi_minor,
            offered: negotiation.offered_bits(),
            selected: negotiation.selected_bits(),
            max_write: negotiation.max_write,
            max_readahead: negotiation.max_readahead,
            max_background: negotiation.max_background,
            congestion_threshold: negotiation.congestion_threshold,
            page_size: negotiation.page_size,
            loops: u16::try_from(facts.loops.map_or(0, |loops| loops.entered)).unwrap_or(u16::MAX),
            abort_bound: facts.abort_bound,
        },
    })
}
