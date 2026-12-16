//! `machine.macos_route`, on the macOS host machine: reports whether the host
//! mounts on APFSX (`ok`), uses NFSv3 (`notice`, naming the reason), or has
//! invalid/conflicting/unsupported route environment settings (`error`). Read-only.
use crate::doctor::verdict::{Status, Verdict};
use layerfs_os::macos_route::{
    MacosRouteDecision, MacosRouteError, MacosRouteReason, MACOS_ROUTE_ENV,
};
use layerfs_protocol::sdk::SdkValue;

/// The check code.
pub const MACOS_ROUTE: &str = "machine.macos_route";

/// Evaluates the current macOS host mount route from process environment.
#[cfg(target_os = "macos")]
pub fn check() -> Option<Verdict> {
    finding(layerfs_os::macos_route::macos_route_from_env())
}

/// Only macOS has the `macos-host` APFSX/NFSv3 mount route gate.
#[cfg(not(target_os = "macos"))]
pub fn check() -> Option<Verdict> {
    None
}

/// Maps a resolved macOS mount route decision or error into a doctor `Verdict`.
pub fn finding(decision: Result<MacosRouteDecision, MacosRouteError>) -> Option<Verdict> {
    match decision {
        Ok(decision) if decision.is_apfs() => None,
        Ok(decision) => {
            let (message, detail) = match &decision.reason {
                MacosRouteReason::VersionBelow27 { version } => (
                    format!(
                        "macOS host mount route fell back to NFSv3: macOS version {version} is below 27 (uses /sbin/mount_nfs)"
                    ),
                    None,
                ),
                MacosRouteReason::VersionUnknown { version } => (
                    match version.as_deref() {
                        Some(v) => format!(
                            "macOS host mount route fell back to NFSv3: macOS version {v:?} could not be parsed (uses /sbin/mount_nfs)"
                        ),
                        None => "macOS host mount route fell back to NFSv3: macOS version could not be determined (uses /sbin/mount_nfs)".to_owned(),
                    },
                    None,
                ),
                MacosRouteReason::PinnedNfs => (
                    "macOS host mount route is forced to NFSv3 by LAYERFS_MACOS_ROUTE=nfs".to_owned(),
                    None,
                ),
                MacosRouteReason::NfsHelperEnv => (
                    "macOS host mount route is set to NFSv3 by LAYERFS_NFS_* helper override".to_owned(),
                    None,
                ),
                MacosRouteReason::Di2Unsupported { detail } => (
                    format!(
                        "macOS host mount route fell back to NFSv3: DiskImages2 is unavailable ({detail})"
                    ),
                    Some(detail.as_str()),
                ),
                MacosRouteReason::AutoSupported | MacosRouteReason::PinnedApfs => return None,
            };
            let evidence = SdkValue::map([
                ("route", SdkValue::text(decision.route.as_str())),
                ("configured", SdkValue::text(decision.mode.as_str())),
                ("reason", SdkValue::text(decision.reason.code())),
                (
                    "os_version",
                    SdkValue::opt_text(decision.os_version.as_deref()),
                ),
                ("nfs_direct", SdkValue::Bool(decision.nfs_direct)),
                ("detail", SdkValue::opt_text(detail)),
            ]);
            Some(Verdict::found(Status::Notice, MACOS_ROUTE, message).evidence(evidence))
        }
        Err(err) => {
            let (evidence, fix) = match &err {
                MacosRouteError::InvalidRoute { value } => (
                    SdkValue::map([
                        ("env", SdkValue::text(MACOS_ROUTE_ENV)),
                        ("value", SdkValue::text(value)),
                        ("reason", SdkValue::text("invalid_env")),
                    ]),
                    "unset LAYERFS_MACOS_ROUTE or set it to auto, apfs, or nfs",
                ),
                MacosRouteError::Conflict => (
                    SdkValue::map([
                        ("env", SdkValue::text(MACOS_ROUTE_ENV)),
                        ("reason", SdkValue::text("conflict")),
                    ]),
                    "unset LAYERFS_MACOS_ROUTE=apfs or unset LAYERFS_NFS_* helper overrides",
                ),
                MacosRouteError::ApfsUnsupported { detail } => (
                    SdkValue::map([
                        ("env", SdkValue::text(MACOS_ROUTE_ENV)),
                        ("reason", SdkValue::text("di2_unsupported")),
                        ("detail", SdkValue::text(detail)),
                    ]),
                    "unset LAYERFS_MACOS_ROUTE or set it to auto or nfs to use NFSv3",
                ),
            };
            Some(
                Verdict::found(Status::Error, MACOS_ROUTE, err.to_string())
                    .evidence(evidence)
                    .no_fix(fix),
            )
        }
    }
}
