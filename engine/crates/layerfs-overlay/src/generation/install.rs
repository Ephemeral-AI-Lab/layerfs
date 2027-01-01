//! Known install: advance the base to a captured generation after history
//! success, keeping later active mutations and the effective live view.
use crate::{Capture, Overlay, OverlayError, OverlayResult};

impl Overlay {
    /// Advances a capture after known history success. The trusted caller must
    /// supply the root constructed/saved/published from this exact capture.
    /// Later active rows and pending replies remain untouched. Physical retire
    /// work is queued; last-owner eligibility/automatic deletion is S6 work.
    /// A merged root installs the same way: every active row of a serial
    /// the merge changed, or under a changed directory, was computed against
    /// the old base, so the caller refuses the install while one exists and
    /// holds later mutations until it is done (`layerfs-store-service`
    /// `workspace/commit/live.rs`). Rows of unchanged serials stay valid over
    /// the new base, which holds the same value for them.
    pub fn install(&self, capture: Capture, root: [u8; 32]) -> OverlayResult<()> {
        self.atomic_cleanup(|| {
            if !self.install_ready(capture)? {
                return Err(OverlayError::BaseSourcesPending);
            }
            self.change_state(|state| {
                state.base_root = root;
                state.installed = capture.generation.0;
                state.captured = None;
                state.captured_revision = None;
                state.sealed_inodes = 0;
                state.sealed_directory_entries = 0;
                Ok(())
            })?;
            self.installed_digests(capture.generation.0);
            self.enqueue(crate::reclaim::RETIRE, 0, capture.generation.0)
        })?;
        if !self.outgoing.borrow().is_empty() {
            self.set_outgoing(std::sync::Arc::from([]));
        }
        Ok(())
    }
    /// Readiness before the one known-install attempt. The daemon fences later
    /// source acquisitions and parks the original job until exact releases.
    pub fn install_ready(&self, capture: Capture) -> OverlayResult<bool> {
        self.checked_capture(capture)?;
        Ok(self.state()?.base_readers == 0)
    }
}
