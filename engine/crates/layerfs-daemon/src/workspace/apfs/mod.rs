//! Native macOS Case-Sensitive APFS (ASIF) CoW Workspace route.
//!
//! Clones an immutable, content-addressed ASIF APFSX base image per committed
//! root via `clonefile(2)`, attaches it with `diskutil image attach`, serves
//! ordinary filesystem calls directly in-kernel at native APFS speed, and
//! synchronizes incremental filesystem deltas back into the Workspace overlay
//! on `status`, `list_changes`, `dirty`, and `commit`.
pub(crate) mod image;
pub(crate) mod manifest;
pub(crate) mod materialize;
pub(crate) mod service;
pub(crate) mod serving;
pub(crate) mod sync;

pub(crate) use image::ApfsCache;
pub(crate) use serving::ApfsExport;
