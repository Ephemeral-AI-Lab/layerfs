//! The typed, read-only view of one durable mount admission.
//!
//! An operator preview and the doctor's worker-side read report the same
//! facts about a holder: its operation identity, the names and place it
//! recorded, and the authority state the Store keeps. This module names that
//! view once, built from a [`GcIntent`]; it never changes an intent.
use crate::records::GcIntent;

/// Publication authority for one successful registration. A reused operation
/// ID does not transfer the earlier registration's permission to write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WriterLabel {
    /// Operation identity used for diagnostics and cleanup.
    pub op: [u8; 16],
    /// The registration's nonce, checked in the publishing transaction.
    pub generation: i64,
}

/// One mount admission as an operator reads it, including the place
/// authority the Store recorded. The view is read-only: building or reading
/// it changes no intent and releases nothing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountHolderView {
    /// The 16-byte operation identity (`gc_intent.op_id`).
    pub op: [u8; 16],
    /// The owning project name, when the Store knows one.
    pub project: Option<String>,
    /// The owning Branch name, when the Store knows one.
    pub branch: Option<String>,
    /// The mounting Workspace identity, when the intent names one.
    pub workspace: Option<[u8; 32]>,
    /// The Sandbox name, when the intent names one.
    pub sandbox: Option<String>,
    /// The machine name, when the intent names one.
    pub machine: Option<String>,
    /// The owning runtime token.
    pub owner_runtime: Option<String>,
    /// The owning boot token.
    pub owner_boot: Option<String>,
    /// The machine or worker generation that placed the intent, when known.
    pub machine_incarnation: Option<String>,
    /// The Sandbox generation that placed the intent, when known.
    pub sandbox_generation: Option<String>,
    /// True when the owner is uncertain and only `Unresolved` may report it.
    pub uncertain: bool,
}

impl MountHolderView {
    /// The view of one mount intent.
    #[must_use]
    pub fn of(intent: &GcIntent) -> Self {
        Self {
            op: intent.op_id,
            project: intent.project.clone(),
            branch: intent.branch.clone(),
            workspace: intent.workspace,
            sandbox: intent.sandbox.clone(),
            machine: intent.machine.clone(),
            owner_runtime: intent.owner_runtime.clone(),
            owner_boot: intent.owner_boot.clone(),
            machine_incarnation: intent.machine_incarnation.clone(),
            sandbox_generation: intent.sandbox_generation.clone(),
            uncertain: intent.uncertain,
        }
    }

    /// The state an operator report shows: `live` or `uncertain`.
    #[must_use]
    pub fn state(&self) -> &'static str {
        if self.uncertain {
            "uncertain"
        } else {
            "live"
        }
    }

    /// A private file call has no machine or Sandbox. Its boot token
    /// identifies the private Workspace without inventing a place.
    #[must_use]
    pub fn private_suffix(workspace: &[u8; 32]) -> String {
        format!("file:{}", layerfs_content::object::hex::hex(workspace))
    }

    fn private_call(&self) -> bool {
        let (Some(workspace), Some(boot)) = (&self.workspace, &self.owner_boot) else {
            return false;
        };
        let Some((_, suffix)) = boot.strip_prefix("boot:").and_then(|s| s.split_once(':')) else {
            return false;
        };
        !self.uncertain && suffix == Self::private_suffix(workspace)
    }

    /// Older unplaced mounts remain protected. A private call's identity
    /// permits operator repair, never automatic proof of abandonment.
    #[must_use]
    pub fn legacy(&self) -> bool {
        self.owner_runtime.is_none()
            || self.owner_boot.is_none()
            || (self.sandbox.is_none() && self.machine.is_none() && !self.private_call())
    }
}
