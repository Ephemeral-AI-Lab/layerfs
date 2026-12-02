//! Where one namespace Sandbox keeps its parts: the same private directory a
//! local Sandbox uses, plus the executable it runs and the private root its
//! mount namespace pivots to.
use crate::spawn::LocalPaths;
use crate::RuntimeError;
use std::path::PathBuf;

/// The daemon executable inside the Sandbox's own `bin` directory, copied
/// there once per Sandbox so nothing about it is read from the host later.
pub(crate) const DAEMON: &str = "layerfs-daemon";
/// The helper executable, copied beside it for the same reason: a later
/// process that reopens the Sandbox runs the helper it was started with.
pub(crate) const HELPER: &str = "layerfs-sandbox-helper";

/// One Sandbox's paths, all fixed from its directory name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Paths {
    /// The Sandbox directory with the setup, overlay, mounts, log and `tmp`.
    pub(crate) local: LocalPaths,
    /// `<directory>/bin`, 0755.
    pub(crate) bin_directory: PathBuf,
    /// `<directory>/bin/<DAEMON>`, 0755 and root-owned.
    pub(crate) bin: PathBuf,
    /// `<directory>/bin/<HELPER>`, 0755 and root-owned.
    pub(crate) helper: PathBuf,
    /// The init stage's inputs, `<directory>/config/helper.spec`, 0600.
    pub(crate) spec: PathBuf,
    /// The image's environment its commands start from,
    /// `<directory>/config/image.env`, 0600 (`linux::environment`); a
    /// Sandbox an earlier build made has none.
    pub(crate) image_environment: PathBuf,
    /// The private root, `<directory>.root`; the init stage mounts the
    /// Sandbox's overlay on it and pivots to it, so it is empty again once the
    /// namespaces end.
    pub(crate) root: PathBuf,
    /// The Sandbox's own writable layer of that overlay,
    /// `<directory>/rootfs/upper`, and the overlay's work directory beside
    /// it: root-owned 0700, and deleted with the directory.
    pub(crate) upper: PathBuf,
    pub(crate) work: PathBuf,
    /// The Sandbox's copy of the bundle's runtime layer (R5),
    /// `<directory>/runtime`, root-owned; absent when the bundle has none.
    /// Copied like the daemon, so a bundle replaced under a running Sandbox
    /// leaves its runtime as it was.
    pub(crate) runtime: PathBuf,
}

impl Paths {
    /// The paths of the Sandbox named by `local`: its directory name is the
    /// Sandbox's name, and its sibling `<name>.root` is the private root.
    pub(crate) fn of(local: LocalPaths) -> Result<Self, RuntimeError> {
        if (local.directory.file_name())
            .and_then(|name| name.to_str())
            .is_none()
        {
            return Err(RuntimeError::Protocol("namespaces Sandbox directory name"));
        }
        let mut root = local.directory.clone().into_os_string();
        root.push(".root");
        Ok(Self {
            bin_directory: local.directory.join("bin"),
            bin: local.directory.join("bin").join(DAEMON),
            helper: local.directory.join("bin").join(HELPER),
            spec: local.directory.join("config").join("helper.spec"),
            image_environment: (local.directory.join("config"))
                .join(crate::backend::namespaces::linux::environment::FILE),
            root: PathBuf::from(root),
            upper: local.directory.join("rootfs").join("upper"),
            work: local.directory.join("rootfs").join("work"),
            runtime: local.directory.join("runtime"),
            local,
        })
    }
}
