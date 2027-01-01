//! Logical terminal close; physical disposal belongs to the Workspace file owner.
use crate::{Overlay, OverlayResult};

impl Overlay {
    /// Closes mutation/acquisition admission. Existing exact consumers keep their
    /// original custody until fenced; no namespace row or payload is swept here.
    pub fn close(&self) -> OverlayResult<()> {
        self.atomic_cleanup(|| {
            self.live()?;
            self.change_state(|state| {
                state.closed = true;
                Ok(())
            })?;
            Ok(())
        })
    }
}
