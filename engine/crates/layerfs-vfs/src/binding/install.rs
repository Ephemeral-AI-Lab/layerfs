//! Prepared immutable binding and one known install attempt, preserving input.
use crate::{BaseView, Workspace, WorkspaceError, WorkspaceResult};
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_overlay::{Capture, Overlay, OverlayError};

/// Scope-checked next immutable root retained before the SQL install attempt.
/// This is not proof of Save/history publication: that remains the caller's
/// exact prerequisite. Refusal/uncertainty returns this input without replay.
pub struct PreparedBase {
    capture: Capture,
    expected: FilesystemRootId,
    next: BaseView,
    /// Sorted serials a merge changed against the root constructed from the
    /// capture; empty when that root itself is installed.
    merged: std::sync::Arc<[u64]>,
    /// A writeback Workspace's install: the changed serials its held check
    /// let the kernel reference (none a regular file), sorted. `None` for
    /// every other Workspace.
    kernel: Option<std::sync::Arc<[u64]>>,
}
impl PreparedBase {
    pub const fn capture(&self) -> Capture {
        self.capture
    }
    pub fn root(&self) -> FilesystemRootId {
        self.next.identity()
    }
    /// The install of a merge: `changed` lists, sorted, the serials whose
    /// value differs between the root constructed from the capture and this
    /// one; the kernel check of a writeback install reads it.
    #[must_use]
    pub fn merged(mut self, changed: std::sync::Arc<[u64]>) -> Self {
        self.merged = changed;
        self
    }
    /// A writeback Workspace's merged install: right before the root it
    /// shows changes, in the install's own owner job, any changed serial
    /// beyond `allowed` that the kernel references as a regular file (one
    /// the mount recorded a kernel name for) refuses it
    /// ([`Overlay::kernel_referenced_since`]).
    #[must_use]
    pub fn kernel_checked(mut self, allowed: Option<std::sync::Arc<[u64]>>) -> Self {
        self.kernel = allowed;
        self
    }
    /// The same prepared root over `client`: a preparer that read through an
    /// operation-local provider hands the install the ordinary one. The
    /// checked root metadata is kept; nothing is read.
    #[must_use]
    pub fn with_client(mut self, client: std::sync::Arc<crate::CanonicalClient>) -> Self {
        self.next = self.next.with_client(client);
        self
    }
}
impl Workspace {
    /// Demand/validate one new canonical root before acquiring install state.
    /// No whole-tree validation/import/materialization is hidden in this step.
    pub fn prepare_base_install(
        &self,
        capture: Capture,
        root: FilesystemRootId,
    ) -> WorkspaceResult<PreparedBase> {
        if capture.engine() != self.route().engine() {
            return Err(OverlayError::Stale.into());
        }
        let base = self.base()?;
        let expected = base.identity();
        if capture.base_root != expected.0.to_bytes() {
            return Err(WorkspaceError::BaseChanged {
                expected: capture.base_root,
                actual: expected.0.to_bytes(),
            });
        }
        let next = base.rebind(root)?;
        Ok(PreparedBase {
            capture,
            expected,
            next,
            merged: std::sync::Arc::from([]),
            kernel: None,
        })
    }
    /// One local install after exact known upstream publication/UpToDate.
    /// Only the bounded SQL transition holds the binding lock; canonical IO was
    /// prepared outside it. On definite/uncertain failure both original error
    /// and prepared root/capture custody return. Never infer or resend history.
    /// Kernel actor composition must preserve this paired binding transition.
    pub fn install_prepared_base(
        &self,
        overlay: &Overlay,
        prepared: PreparedBase,
    ) -> Result<(), (WorkspaceError, PreparedBase)> {
        if prepared.capture.engine() != self.route().engine() {
            return Err((OverlayError::Stale.into(), prepared));
        }
        let mut base = match self.base.write() {
            Ok(base) => base,
            Err(_) => return Err((WorkspaceError::BindingPoisoned, prepared)),
        };
        if base.identity() != prepared.expected {
            return Err((
                WorkspaceError::BaseChanged {
                    expected: prepared.expected.0.to_bytes(),
                    actual: base.identity().0.to_bytes(),
                },
                prepared,
            ));
        }
        // A merge never changes the content of a file a mount's kernel reads
        // from a local copy: the Commit's held check fenced the changed
        // serials (but those whose content stays) against new pins
        // (`pins.rs`); this is its last look.
        let pinned = self.pins.pinned_fenced();
        if !pinned.is_empty() {
            return Err((WorkspaceError::KernelReferenced(pinned), prepared));
        }
        // A first LOOKUP after the held check would cache the old size of a
        // file the merge changes; owner jobs are serial, so none lands
        // between this check and the install below.
        if let Some(allowed) = &prepared.kernel {
            match overlay.kernel_referenced_since(&prepared.merged, allowed) {
                Ok(found) if found.is_empty() => {}
                Ok(found) => return Err((WorkspaceError::KernelReferenced(found), prepared)),
                Err(error) => return Err((error.into(), prepared)),
            }
        }
        if let Err(error) = overlay.install(prepared.capture, prepared.next.identity().0.to_bytes())
        {
            return Err((error.into(), prepared));
        }
        // No fallible work follows known SQL success; old immutable plans own
        // their separate client/root and do not observe this pointer change.
        // A scoped preparer may carry an operation-local provider and its
        // retained failure state. Install shares the checked metadata/root,
        // while the original binding retains its original provider owner.
        let original_client = base.client();
        *base = prepared.next.with_client(original_client);
        // An open that read the old base before this and pins after it is
        // served as before (`pins.rs`).
        self.pins.installed();
        Ok(())
    }
}

impl std::fmt::Debug for PreparedBase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedBase")
            .field("capture", &self.capture)
            .field("expected", &self.expected)
            .field("next", &self.next.identity())
            .finish()
    }
}
