//! Flush the host NFS client before Commit or on an explicit Drain.
use super::{
    super::{Failure, Service},
    custody::Exported,
    helper::{Address, Helper, Ran},
};
use layerfs_protocol::daemon::{ControlCode, WorkspaceToken};
use std::path::Path;

impl Service {
    /// Before a Commit: the client writes back what it buffered, and the
    /// export closes its implicit file descriptors. Runs outside the
    /// registry lock; a Workspace without an export has nothing to flush. It
    /// lasts as long as the client's write-back.
    pub(crate) fn flush_export(&self, token: WorkspaceToken) -> Result<(), Failure> {
        const PHASE: &str = "commit:flush";
        let Some(exported) = self.export_for(token, false)? else {
            return Ok(());
        };
        exported.flush(None, PHASE)?;
        exported
            .server
            .close_files()
            .map_err(|failure| Failure::kernel(ControlCode::Failed, PHASE, failure.to_string()))?;
        Ok(())
    }
    /// Beside no other operation of the Workspace, the host's NFS client
    /// writes back every write it holds: one a program has finished can stay
    /// there, unseen by the export, until the file is closed. One attempt,
    /// outside the registry lock, refused `Failed` at `phase`. Nothing
    /// without an idle serving export. A Commit flushes itself. A program
    /// that rewrites one file without a pause can draw the write-back out, so
    /// it runs in a helper, which ends at the helpers' deadline
    /// ([`ExportServingConfig::write_back`](super::export::ExportServingConfig)).
    pub(crate) fn flush_client(
        &self,
        token: WorkspaceToken,
        phase: &'static str,
    ) -> Result<(), Failure> {
        let Some(exported) = self.export_for(token, true)? else {
            return Ok(());
        };
        // The daemon's own file can be gone (a rebuild, an upgrade): the flush
        // then runs in this process, as a Commit's does.
        let own = (exported.serving.config.write_back.as_ref())
            .filter(|helper| (helper.0.first()).is_some_and(|file| Path::new(file).exists()));
        exported.flush(own, phase)
    }
}

impl Exported {
    /// Use the configured helper first, then Drain's executable if available,
    /// otherwise flush the export volume in this process.
    fn flush(&self, fallback: Option<&Helper>, phase: &'static str) -> Result<(), Failure> {
        let serving = &self.serving;
        let directory = &self.ready.directory;
        let helper = serving.config.mounter.flush.as_ref().or(fallback);
        let flushed = match helper {
            None => flush_volume(Path::new(directory)),
            Some(helper) => match serving
                .helpers
                .run(helper, &Address::of(&self.server), directory)
            {
                Ran::Done => Ok(()),
                Ran::Busy(detail)
                | Ran::Failed(detail)
                | Ran::Signaled(detail)
                | Ran::Interrupted(detail, _) => Err(detail),
            },
        };
        flushed.map_err(|detail| Failure::kernel(ControlCode::Failed, phase, detail))
    }
}

/// The export volume's own flush on macOS. A failed `sync_volume_np` refuses
/// the call, as a failed flush helper does: `sync(2)` may return before the
/// writes are flushed, so it cannot stand in for the waited flush.
#[cfg(target_os = "macos")]
pub fn flush_volume(directory: &Path) -> Result<(), String> {
    layerfs_os::process::sync_volume_wait(directory)
        .map_err(|error| format!("sync_volume_np({}): {error}", directory.display()))
}

#[cfg(not(target_os = "macos"))]
pub fn flush_volume(_directory: &Path) -> Result<(), String> {
    nix::unistd::sync();
    Ok(())
}
