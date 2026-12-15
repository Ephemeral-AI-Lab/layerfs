//! Pure control-slot and retained-failure values, observed by the integration
//! tests in `tests/`.
//!
//! `#[doc(hidden)]` keeps this module out of rustdoc; it is not access
//! control. The values are the daemon's state machine with no I/O seam, so
//! the only place a test can reach them is a re-export: product `src/` may
//! not carry a test-only `cfg` attribute (the product-boundary guard rejects
//! it). Keep the documented `application` exports to the startup API
//! (`Application`, `ApplicationError`, `ConnectionFailure`); anything a test
//! reads belongs here, behind this module's one name.

#[doc(hidden)]
pub use super::connection::retained::{
    RetainedFailure, RetainedFailures, RetainedSnapshot, LIMIT, TTL,
};
#[doc(hidden)]
pub use super::connection::slots::{
    disposition, recovery_request, AdmissionClass, Disposition, Failed, Finished, Phase, SlotClass,
    SlotCounts, SlotTicket, Slots, RESERVED_SLOTS,
};
#[doc(hidden)]
pub use super::startup::trim::{run as trim_after_quiet, Quiet};
#[doc(hidden)]
pub use super::table::Table;

#[doc(hidden)]
pub use crate::operator::list_changes::changes_of;

/// The daemon's production export serving (on macOS, APFSX with the cold-NFS
/// route), assembled from a setup exactly as startup does.
#[doc(hidden)]
pub use super::startup::serving::assemble_export;

#[cfg(target_os = "macos")]
#[doc(hidden)]
pub mod apfs {
    pub use crate::workspace::apfs::commit::produce_direct_root;
    pub use crate::workspace::apfs::inspect::{diff_live, ApfsChange, ApfsDiffSummary};
    pub use crate::workspace::apfs::manifest::{EntryKind, Manifest, ManifestEntry};
    pub use crate::workspace::apfs::oracle::{
        compact_intervals, DirOracleEntry, LazyBlockTracker, LazyDirOracleSpec, LazyScanOracle,
    };
    pub use crate::workspace::apfs::plan::{plan_direct_commit, ChangePlan, DirectPlan};
    pub use crate::workspace::apfs::scan::{is_clean_against_manifest, scan_live, LiveScan};
    pub use crate::workspace::apfs::serving::refresh_toggled_entries;
    pub use crate::workspace::apfs::synth_blank::write_blank_apfsx_template;
    pub use crate::workspace::apfs::synth_template::synthesize_to_raw;

    /// Whether the lazy scan oracle of `token`'s mounted APFSX Workspace
    /// still prunes; `None` without a Lazy HTTP mount.
    pub fn lazy_oracle_enabled(
        service: &crate::workspace::Service,
        token: layerfs_protocol::daemon::WorkspaceToken,
    ) -> Option<bool> {
        service
            .apfs_export(token)
            .ok()
            .flatten()?
            .lazy_oracle_enabled()
    }

    pub fn enable_cold_nfs(config: &mut crate::workspace::ExportServingConfig) {
        if let Some(apfs) = config.apfs.as_ref() {
            apfs.enable_cold_nfs();
        }
    }
}
