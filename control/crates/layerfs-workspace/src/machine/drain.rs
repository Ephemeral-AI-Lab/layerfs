//! The Workspace unmount a Sandbox close runs on each Workspace it still
//! holds ([`WorkspaceDrain`], declared by the Sandbox crate).
use layerfs_sandbox::lifecycle::serve::WorkspaceDrain;
use layerfs_sandbox::route::machine::Host;

/// [`crate::machine::serve::unmount`], discarding and forced.
pub struct Drain;

impl WorkspaceDrain for Drain {
    fn drain(&self, host: &Host, path: &str) {
        // on the Workspace's own Store (records layout 4)
        let host = crate::machine::serve::recorded(host, path)
            .and_then(|(_, record)| crate::machine::serve::on_workspace(host, record.as_ref()))
            .unwrap_or_else(|_| host.clone());
        let _ = crate::machine::serve::unmount(&host, Some(path), true, true);
    }
}
