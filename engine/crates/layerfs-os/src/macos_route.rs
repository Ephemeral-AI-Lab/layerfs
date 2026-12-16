//! Shared macOS host mount route selection (`apfs` vs `nfs`).
use std::{fmt, io};

/// Environment variable selecting the macOS host mount route (`auto`, `apfs`, or `nfs`).
pub const MACOS_ROUTE_ENV: &str = "LAYERFS_MACOS_ROUTE";
/// Environment variables configuring custom NFS helper commands.
pub const NFS_MOUNT_ENV: &str = "LAYERFS_NFS_MOUNT";
/// Custom NFS unmount helper environment variable.
pub const NFS_UNMOUNT_ENV: &str = "LAYERFS_NFS_UNMOUNT";
/// Custom NFS forced-unmount helper environment variable.
pub const NFS_FORCE_ENV: &str = "LAYERFS_NFS_FORCE";
/// Custom NFS flush helper environment variable.
pub const NFS_FLUSH_ENV: &str = "LAYERFS_NFS_FLUSH";
/// All `LAYERFS_NFS_*` helper override environment variables.
pub const NFS_HELPER_ENVS: [&str; 4] =
    [NFS_MOUNT_ENV, NFS_UNMOUNT_ENV, NFS_FORCE_ENV, NFS_FLUSH_ENV];
/// Minimum macOS product major version required for default `auto` APFSX routing.
pub const APFS_MIN_MACOS_MAJOR: u32 = 27;

/// Configured `LAYERFS_MACOS_ROUTE` mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacosRouteMode {
    /// Automatic selection based on macOS major version and DiskImages2 support.
    Auto,
    /// Force native APFSX route (fails without fallback if unsupported).
    Apfs,
    /// Force loopback NFSv3 route.
    Nfs,
}

impl MacosRouteMode {
    /// Lowercase configuration name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Apfs => "apfs",
            Self::Nfs => "nfs",
        }
    }

    /// Parses an optional `LAYERFS_MACOS_ROUTE` value (`None` or empty defaults to `Auto`).
    pub fn parse(value: Option<&str>) -> Result<Self, MacosRouteError> {
        match value {
            None | Some("") => Ok(Self::Auto),
            Some(v) if v.eq_ignore_ascii_case("auto") => Ok(Self::Auto),
            Some(v) if v.eq_ignore_ascii_case("apfs") => Ok(Self::Apfs),
            Some(v) if v.eq_ignore_ascii_case("nfs") => Ok(Self::Nfs),
            Some(v) => Err(MacosRouteError::InvalidRoute {
                value: v.to_owned(),
            }),
        }
    }
}

/// Effective macOS host mount route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacosRoute {
    /// Native Case-Sensitive APFS (`APFSX`, DiskImages2).
    Apfs,
    /// Loopback NFSv3.
    Nfs,
}

impl MacosRoute {
    /// Lowercase route name (`"apfs"` or `"nfs"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apfs => "apfs",
            Self::Nfs => "nfs",
        }
    }
}

/// Parsed macOS product version (`major.minor.patch`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacosVersion {
    /// Major product version (for example `27` in `27.2.1`).
    pub major: u32,
    /// Minor product version.
    pub minor: u32,
    /// Patch product version.
    pub patch: u32,
}

impl MacosVersion {
    /// Parses `kern.osproductversion` text (`major`, `major.minor`, or `major.minor.patch`).
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let mut parts = text.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let minor = match parts.next() {
            Some(p) => p.parse::<u32>().ok()?,
            None => 0,
        };
        let patch = match parts.next() {
            Some(p) => p.parse::<u32>().ok()?,
            None => 0,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

/// Why a macOS mount route was selected.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MacosRouteReason {
    /// `auto` selected APFSX (macOS major >= 27 and DiskImages2 supported).
    AutoSupported,
    /// `auto` fell back to NFSv3 because macOS major version is below 27.
    VersionBelow27 {
        /// Observed `kern.osproductversion` string.
        version: String,
    },
    /// `auto` fell back to NFSv3 because macOS version could not be read or parsed.
    VersionUnknown {
        /// Raw `kern.osproductversion` string, if any was read.
        version: Option<String>,
    },
    /// `auto` fell back to NFSv3 because DiskImages2 support check failed.
    Di2Unsupported {
        /// Missing DiskImages2 library, class, or selector detail.
        detail: String,
    },
    /// `LAYERFS_MACOS_ROUTE=apfs` forced APFSX.
    PinnedApfs,
    /// `LAYERFS_MACOS_ROUTE=nfs` forced NFSv3.
    PinnedNfs,
    /// One or more `LAYERFS_NFS_*` helper overrides selected NFSv3.
    NfsHelperEnv,
}

impl MacosRouteReason {
    /// Stable short code for diagnostics and logs.
    pub fn code(&self) -> &'static str {
        match self {
            Self::AutoSupported => "auto_supported",
            Self::VersionBelow27 { .. } => "version_below_27",
            Self::VersionUnknown { .. } => "version_unknown",
            Self::Di2Unsupported { .. } => "di2_unsupported",
            Self::PinnedApfs => "pinned_apfs",
            Self::PinnedNfs => "pinned_nfs",
            Self::NfsHelperEnv => "nfs_helper_env",
        }
    }
}

/// Resolved macOS host mount route and its explanation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MacosRouteDecision {
    /// Configured `LAYERFS_MACOS_ROUTE` mode.
    pub mode: MacosRouteMode,
    /// Effective route (`Apfs` or `Nfs`).
    pub route: MacosRoute,
    /// Why `route` was chosen.
    pub reason: MacosRouteReason,
    /// Observed macOS product version string, if readable.
    pub os_version: Option<String>,
    /// Whether in-process XDR NFS mounting (`direct.rs`) may be used on the NFS route.
    /// False on macOS `< 27` (or unknown version), so `/sbin/mount_nfs` and `/sbin/umount` run instead.
    pub nfs_direct: bool,
}

impl MacosRouteDecision {
    /// True when the effective route is `APFSX`.
    pub fn is_apfs(&self) -> bool {
        self.route == MacosRoute::Apfs
    }
}

/// Invalid or conflicting macOS route configuration, or forced APFSX on an unsupported host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MacosRouteError {
    /// `LAYERFS_MACOS_ROUTE` has an unrecognized value.
    InvalidRoute {
        /// The unrecognized environment variable value.
        value: String,
    },
    /// `LAYERFS_MACOS_ROUTE=apfs` conflicts with `LAYERFS_NFS_*` helper overrides.
    Conflict,
    /// `LAYERFS_MACOS_ROUTE=apfs` was requested, but DiskImages2 is unavailable.
    ApfsUnsupported {
        /// Missing DiskImages2 library, class, or selector detail.
        detail: String,
    },
}

impl MacosRouteError {
    /// Converts the route error to a standard `io::Error` (`InvalidInput` or `Unsupported`).
    pub fn to_io_error(&self) -> io::Error {
        let kind = match self {
            Self::InvalidRoute { .. } | Self::Conflict => io::ErrorKind::InvalidInput,
            Self::ApfsUnsupported { .. } => io::ErrorKind::Unsupported,
        };
        io::Error::new(kind, self.to_string())
    }
}

impl fmt::Display for MacosRouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRoute { value } => write!(
                f,
                "invalid {MACOS_ROUTE_ENV} value {value:?}: expected auto, apfs, or nfs"
            ),
            Self::Conflict => write!(
                f,
                "conflicting macOS mount route: {MACOS_ROUTE_ENV}=apfs cannot be combined with LAYERFS_NFS_* helper overrides"
            ),
            Self::ApfsUnsupported { detail } => write!(
                f,
                "{MACOS_ROUTE_ENV}=apfs requested, but DiskImages2 is unavailable: {detail}"
            ),
        }
    }
}

impl std::error::Error for MacosRouteError {}

/// Injectable inputs for pure [`resolve_macos_route_with`] evaluation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MacosRouteInput<'a> {
    /// Value of `LAYERFS_MACOS_ROUTE`, if set.
    pub route_env: Option<&'a str>,
    /// True if any of `LAYERFS_NFS_MOUNT` / `_UNMOUNT` / `_FORCE` / `_FLUSH` is set.
    pub nfs_helper_set: bool,
    /// Value of `kern.osproductversion`, if available.
    pub os_version: Option<&'a str>,
    /// Result of `di2_support()`: `Ok(())` when supported, `Err(detail)` when unsupported.
    pub di2_supported: Result<(), &'a str>,
}

/// Pure route decision function with injectable version and DiskImages2 capability.
pub fn resolve_macos_route_with(
    input: MacosRouteInput<'_>,
) -> Result<MacosRouteDecision, MacosRouteError> {
    let mode = MacosRouteMode::parse(input.route_env)?;
    let os_version = input
        .os_version
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let parsed_version = os_version.as_deref().and_then(MacosVersion::parse);
    let is_27_plus = parsed_version.is_some_and(|v| v.major >= APFS_MIN_MACOS_MAJOR);

    if input.nfs_helper_set {
        if mode == MacosRouteMode::Apfs {
            return Err(MacosRouteError::Conflict);
        }
        return Ok(MacosRouteDecision {
            mode,
            route: MacosRoute::Nfs,
            reason: MacosRouteReason::NfsHelperEnv,
            os_version,
            nfs_direct: is_27_plus,
        });
    }

    match mode {
        MacosRouteMode::Nfs => Ok(MacosRouteDecision {
            mode,
            route: MacosRoute::Nfs,
            reason: MacosRouteReason::PinnedNfs,
            os_version,
            nfs_direct: is_27_plus,
        }),
        MacosRouteMode::Apfs => match input.di2_supported {
            Ok(()) => Ok(MacosRouteDecision {
                mode,
                route: MacosRoute::Apfs,
                reason: MacosRouteReason::PinnedApfs,
                os_version,
                nfs_direct: false,
            }),
            Err(detail) => Err(MacosRouteError::ApfsUnsupported {
                detail: detail.to_owned(),
            }),
        },
        MacosRouteMode::Auto => {
            if !is_27_plus {
                let reason = match parsed_version {
                    Some(_) => MacosRouteReason::VersionBelow27 {
                        version: os_version.clone().unwrap_or_default(),
                    },
                    None => MacosRouteReason::VersionUnknown {
                        version: os_version.clone(),
                    },
                };
                return Ok(MacosRouteDecision {
                    mode,
                    route: MacosRoute::Nfs,
                    reason,
                    os_version,
                    nfs_direct: false,
                });
            }
            match input.di2_supported {
                Ok(()) => Ok(MacosRouteDecision {
                    mode,
                    route: MacosRoute::Apfs,
                    reason: MacosRouteReason::AutoSupported,
                    os_version,
                    nfs_direct: false,
                }),
                Err(detail) => Ok(MacosRouteDecision {
                    mode,
                    route: MacosRoute::Nfs,
                    reason: MacosRouteReason::Di2Unsupported {
                        detail: detail.to_owned(),
                    },
                    os_version,
                    nfs_direct: true,
                }),
            }
        }
    }
}

/// Returns the cached macOS product version (`kern.osproductversion`).
#[cfg(target_os = "macos")]
pub fn macos_product_version() -> io::Result<String> {
    crate::process::product_version()
}

/// Resolves the macOS mount route using a custom environment-variable lookup function.
#[cfg(target_os = "macos")]
pub fn macos_route_from_lookup<F>(mut lookup: F) -> Result<MacosRouteDecision, MacosRouteError>
where
    F: FnMut(&str) -> Option<String>,
{
    let route_env = lookup(MACOS_ROUTE_ENV);
    let mode = MacosRouteMode::parse(route_env.as_deref())?;
    let nfs_helper_set = NFS_HELPER_ENVS
        .iter()
        .any(|name| lookup(name).is_some_and(|v| !v.trim().is_empty()));
    let os_version = macos_product_version().ok();
    let is_27_plus = os_version
        .as_deref()
        .and_then(MacosVersion::parse)
        .is_some_and(|v| v.major >= APFS_MIN_MACOS_MAJOR);

    // Only query DiskImages2 when the route may use APFSX.
    let di2_detail = if !nfs_helper_set
        && (mode == MacosRouteMode::Apfs || (mode == MacosRouteMode::Auto && is_27_plus))
    {
        match crate::process::di2_support() {
            crate::process::Di2Support::Supported => Ok(()),
            crate::process::Di2Support::Unsupported(missing) => Err(missing.to_string()),
        }
    } else {
        Ok(())
    };

    resolve_macos_route_with(MacosRouteInput {
        route_env: route_env.as_deref(),
        nfs_helper_set,
        os_version: os_version.as_deref(),
        di2_supported: di2_detail.as_ref().map(|_| ()).map_err(String::as_str),
    })
}

/// Resolves the macOS mount route from the current process environment.
#[cfg(target_os = "macos")]
pub fn macos_route_from_env() -> Result<MacosRouteDecision, MacosRouteError> {
    macos_route_from_lookup(|name| std::env::var(name).ok())
}
