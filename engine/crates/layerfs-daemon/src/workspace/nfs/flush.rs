//! The host's NFS client writes back what it holds: before a Commit, at a
//! `Drain` (which a status sends first) and before a normal unmount's dirty
//! check ([`super::export`]).
use super::{
    super::{
        kernel::Kernel,
        registry::{bound, idle},
        Failure, Service,
    },
    export::{kernel_failure, ExportServing},
    helper::{Address, Helper, Ran},
};
use layerfs_protocol::daemon::{Activity, ControlCode, DirtyReport, WorkspaceToken};
use std::path::Path;

impl Service {
    /// Before a Commit: the client writes back what it buffered, and the
    /// export closes its implicit file descriptors. Runs outside the
    /// registry lock; a Workspace without an export has nothing to flush. It
    /// lasts as long as the client's write-back.
    pub(crate) fn flush_export(&self, token: WorkspaceToken) -> Result<(), Failure> {
        const PHASE: &str = "commit:flush";
        let (server, directory) = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            match &bound(&entries, token)?.kernel {
                Kernel::Exported(exported) => {
                    (exported.server.clone(), exported.ready.directory.clone())
                }
                _ => return Ok(()),
            }
        };
        if let Some(serving) = self.export.as_ref() {
            let helper = serving.config.mounter.flush.as_ref();
            serving.flush(helper, &Address::of(&server), &directory, PHASE)?;
        }
        server
            .close_files()
            .map_err(|failure| kernel_failure(ControlCode::Failed, PHASE, failure.to_string()))?;
        Ok(())
    }
    /// Beside no other operation of the Workspace, the host's NFS client
    /// writes back every write it holds: one a program has finished can stay
    /// there, unseen by the export, until the file is closed. One attempt,
    /// outside the registry lock, refused `Failed` at `phase`. Nothing
    /// without a serving export. While the Workspace is not idle it is refused
    /// as admission would when `idle_only`; else nothing is asked for: a
    /// Commit flushes itself, and a status then says what runs. A program
    /// that rewrites one file without a pause can draw the write-back out, so
    /// it runs in a helper, which ends at the helpers' deadline
    /// ([`ExportServingConfig::write_back`](super::export::ExportServingConfig)).
    pub(crate) fn flush_client(
        &self,
        token: WorkspaceToken,
        phase: &'static str,
        idle_only: bool,
    ) -> Result<(), Failure> {
        let (address, directory) = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let value = bound(&entries, token)?;
            if idle_only {
                idle(value)?;
            }
            match &value.kernel {
                Kernel::Exported(exported) if value.activity == Activity::Idle => (
                    Address::of(&exported.server),
                    exported.ready.directory.clone(),
                ),
                _ => return Ok(()),
            }
        };
        let Some(serving) = self.export.as_ref() else {
            return Ok(());
        };
        // The daemon's own file can be gone (a rebuild, an upgrade): the flush
        // then runs in this process, as a Commit's does.
        let own = (serving.config.write_back.as_ref())
            .filter(|helper| (helper.0.first()).is_some_and(|file| Path::new(file).exists()));
        let helper = serving.config.mounter.flush.as_ref().or(own);
        serving.flush(helper, &address, &directory, phase)
    }
    /// Before a normal unmount's dirty check: the client's held writes are
    /// changes too, and the client unmount would send them only after that
    /// check, into a Workspace about to close. Not asked for when known
    /// changes refuse the unmount already: they are answered, and that answer
    /// stands. A second look could find them gone with the Commit that held
    /// them, and a held write nobody asked for. A Workspace that is not idle
    /// refuses here for the same reason. A client that cannot be asked may
    /// hold one, so its failure refuses the unmount (`unmount:flush`), unless
    /// the host no longer lists the mount: nothing is held then.
    pub(crate) fn flush_for_unmount(
        &self,
        token: WorkspaceToken,
    ) -> Result<Option<DirtyReport>, Failure> {
        let (directory, tracked) = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let value = bound(&entries, token)?;
            match &value.kernel {
                Kernel::Exported(exported) => (exported.ready.directory.clone(), exported.tracked),
                // Another unmount has it, and puts it back if the client is
                // busy: this one would then go on without a flush of its own.
                Kernel::ExportLeaving(_) => return idle(value).map(|()| None),
                _ => return Ok(None),
            }
        };
        let known = self.dirty(token)?;
        if known.is_some() {
            return Ok(known);
        }
        let Err(failure) = self.flush_client(token, "unmount:flush", true) else {
            return Ok(None);
        };
        let gone = tracked
            && (self.export.as_ref())
                .is_some_and(|serving| matches!(serving.is_mounted(&directory), Ok(false)));
        match gone {
            true => Ok(None),
            false => Err(failure),
        }
    }
}

impl ExportServing {
    /// One flush of the client mounted at `directory`: by `helper`, else the
    /// export volume's own.
    fn flush(
        &self,
        helper: Option<&Helper>,
        address: &Address,
        directory: &str,
        phase: &'static str,
    ) -> Result<(), Failure> {
        let flushed = match helper {
            None => flush_volume(Path::new(directory)),
            Some(helper) => match self.helpers.run(helper, address, directory) {
                Ran::Done => Ok(()),
                Ran::Busy(detail)
                | Ran::Failed(detail)
                | Ran::Signaled(detail)
                | Ran::Interrupted(detail, _) => Err(detail),
            },
        };
        flushed.map_err(|detail| kernel_failure(ControlCode::Failed, phase, detail))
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

#[cfg(all(unix, not(target_os = "macos")))]
pub fn flush_volume(_directory: &Path) -> Result<(), String> {
    nix::unistd::sync();
    Ok(())
}

#[cfg(not(unix))]
pub fn flush_volume(_directory: &Path) -> Result<(), String> {
    Err("the Unix mount flush is unavailable".into())
}
