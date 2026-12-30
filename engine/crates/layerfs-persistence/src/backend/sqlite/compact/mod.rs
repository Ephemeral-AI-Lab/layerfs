//! §7 SQLite Store compaction: mark, rebuild, immutable verification and the
//! atomic install.
//!
//! One call takes the Store's writer lane before it registers its admission
//! intent, runs the T7.2 mark in the same exclusive window, seals the file
//! (checkpoint, checked close, sidecar check and `(size, mtime, change
//! counter)` capture), and then either stops on the §3 `none` path or builds a
//! per-run `.lfs-rebuild-<scope>-<op>-<nonce>.db` beside it, verifies
//! it through an `immutable=1` URI, and renames it into place at `G → G+1`.
//! Publish a locked v1 marker at admission and replace it with a locked
//! copy carrying the report after verification. A live worker holds the
//! lock across settlement. Unwinding and process death both release it.
//! Progress stays in callbacks. New markers project as coarse `mark`,
//! while legacy phases and owner evidence still read as written.
//!
//! The T7.2 mark already resolves every logical reference and delta base, so
//! the bytes of packs that hold no reached object are the refined dead bytes:
//! §7's step-4 payload sweep cannot discover another live object on SQLite.
//! `deadBytesRefined` therefore equals `deadBytesBound` on the `none` path (as
//! §11 requires) and on a `rebuild` too, because there is no second payload
//! sweep to refine the bound with (#42 A10).
//!
//! The module is split by phase: [`types`] (the §7/§11 shapes), [`op`] (the
//! `.compact-op` sidecar), [`build`] with [`space`] (the fresh file's size
//! during the load), [`lengths`] (every pack's stored length, in bounded
//! memory), [`window`] (the pack copy's windows and the sealed file's
//! read-ahead), [`repack`] (retained packs written again without
//! their dead records) and [`values`] (only the inode value blocks a kept leaf
//! reads are copied), [`verify`] with [`staged`] (the pass over the staged
//! packs and their locators), [`install`], [`receipt`] and [`run`] (the
//! orchestration on `SqliteHandles`).

// Only Linux and macOS install a replacement SQLite file. Keep the
// shared pack readers, status decoder and upgrade checks on every host.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod artifacts;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod build;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod install;
mod lengths;
mod op;
mod receipt;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod repack;
mod run;
pub(crate) mod source;
mod space;
mod staged;
mod types;
mod values;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod verify;
pub(crate) mod visit;
mod window;

pub use lengths::PackLengths;
pub use op::{checked_compact_op_status, compact_op_status, CompactOpStatus};
pub use receipt::receipt;
pub use space::{peak_temp_bytes, reserve, source_mmap, trim, SRC_MMAP_BYTES};
pub use staged::{PackScan, Rewritten, StagedLocators};
pub use types::{db_error, io_error};
pub use values::verify as verify_inode_blocks;
pub use window::{staged_windows, windows, Window, GAP_BYTES, WINDOW_BYTES};
