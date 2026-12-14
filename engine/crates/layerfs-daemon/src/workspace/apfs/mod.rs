//! Native macOS Case-Sensitive APFS (`APFSX`, DiskImages2) CoW Workspace route.
//!
//! Attaches immutable content-addressed APFSX base images (or zero-copy
//! synthesized APFSX images over local `.raw` or loopback HTTP/1.1 + `.shadow`)
//! via in-process `DiskImages2.framework` and `mount_apfs` (`union -> update`),
//! serves all filesystem calls in-kernel at native APFS speed, performs
//! `getattrlistbulk(2)` live Commit construction and inspection without staging
//! payloads through `overlay.sqlite`, and tears down via `unmount(2)` + `DKIOCEJECT`.
pub(crate) mod commit;
pub(crate) mod commit_large;
pub(crate) mod ejector;
pub(crate) mod image;
pub(crate) mod inspect;
pub(crate) mod lazy_cache;
pub(crate) mod lazy_http;
pub(crate) mod manifest;
pub(crate) mod materialize;
pub(crate) mod oracle;
pub(crate) mod plan;
pub(crate) mod pool;
pub(crate) mod prime;
pub(crate) mod reconcile;
pub(crate) mod scan;
pub(crate) mod service;
pub(crate) mod serving;
pub(crate) mod synth;
pub(crate) mod synth_blank;
pub(crate) mod synth_btree;
pub(crate) mod synth_template;
pub(crate) mod synth_walk;
pub(crate) mod wal_roots;

pub(crate) use image::ApfsCache;
pub(crate) use serving::ApfsExport;
