//! Native macOS Case-Sensitive APFS (`APFSX`, sparse `CRawDiskImage`) CoW
//! Workspace route.
//!
//! Clones an immutable, content-addressed sparse raw APFSX base image per
//! committed root via `clonefile(2)`, attaches with `hdiutil attach -nomount`
//! and `mount_apfs`, serves all filesystem calls in-kernel at native APFS
//! speed, performs direct-from-APFSX Commit construction and `getattrlistbulk`
//! inspection without staging payloads through `overlay.sqlite`, and tears
//! down via `unmount(2)` + `DKIOCEJECT`.
pub(crate) mod commit;
pub(crate) mod image;
pub(crate) mod inspect;
pub(crate) mod manifest;
pub(crate) mod materialize;
pub(crate) mod plan;
pub(crate) mod scan;
pub(crate) mod service;
pub(crate) mod serving;

pub(crate) use image::ApfsCache;
pub(crate) use serving::ApfsExport;
