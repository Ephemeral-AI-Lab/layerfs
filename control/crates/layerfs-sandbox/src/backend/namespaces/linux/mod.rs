//! Linux platform facts, which only the namespaces backend's host has: the
//! `mountinfo` table (process facts from `/proc` are
//! `layerfs_os::process`, layerfs-project#112). The namespaces backend, and
//! the process one for the host environment, read these facts for its
//! overlay's filesystem, and a removal reads the mounts under a folder
//! before it deletes it. Only facts live here; the daemon lifecycle both
//! backends use is `crate::shared`, which reaches this module as `os`.
//! `confined` is the open and `stat` of an inspection read
//! (layerfs-project#178). `environment` is a command's environment: its
//! image's, LayerFS's own, then its caller's. The command filter (`super::seccomp`, the crate's
//! one audited `unsafe` module) and a Sandbox's own network
//! (`super::network`) are the backend's siblings of this folder.
#[cfg(target_os = "linux")]
pub(crate) mod confined;
pub mod environment;
#[cfg(target_os = "linux")]
pub(crate) mod host_checks;
#[cfg(target_os = "linux")]
pub(crate) mod mounts;
pub mod runtime;
