//! Typed independently owned captured read windows through the real SQL owner.
use crate::OwnerClient;
use layerfs_overlay::{CapturedReader, LocalRead};
use layerfs_vfs::{OverlayFileRead, WorkspaceError, WorkspaceResult};
impl OverlayFileRead for OwnerClient {
    fn captured_read(
        &self,
        reader: CapturedReader,
        serial: u64,
        offset: u64,
        length: u32,
    ) -> WorkspaceResult<Option<LocalRead>> {
        if length as usize > layerfs_overlay::READ_WINDOW {
            return Err(layerfs_overlay::OverlayError::Invalid("read window").into());
        }
        let pending = self
            .captured_read(
                self.bound_route()
                    .map_err(|cause| WorkspaceError::Service(Box::new(cause)))?,
                reader,
                serial,
                offset,
                length,
            )
            .map_err(|cause| WorkspaceError::Service(Box::new(cause)))?;
        let done = pending;
        Ok(done)
    }
}
