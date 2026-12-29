//! §7 SQLite Store compaction: mark, rebuild, immutable verification and the
//! atomic install.
//!
//! One call takes the Store's writer lane before it registers its admission
//! intent, runs the T7.2 mark in the same exclusive window, seals the file
//! (checkpoint, checked close, sidecar check and `(size, mtime, change
//! counter)` capture), and then either stops on the §3 `none` path or builds a
//! per-run `<store>.lfs-rebuild-<catalog>-<op>-<nonce>.db` beside it, verifies
//! it through an `immutable=1` URI, and renames it into place at `G → G+1`.
//! `<store>.compact-op` keeps the v1 record with invariant `phase=compact`: one
//! write at admission before any scratch (`returned=false`, no report) and one
//! after verification before the rename carrying tuple, digest and
//! `InstalledReport` (a conditional `returned` rewrite on unwind or failed
//! settle aside). External status and live-owner `BusyOp` report that `compact`
//! phase as coarse `mark` (an admitted run with no saved step), while legacy
//! records read their recorded phase verbatim; legacy fixed scratch suffixes
//! serve only legacy settlement and the unrecorded-stray refusal. A record
//! whose owner is provably live is not a leftover: the next call refuses `Busy`
//! and a settle removes the record only while it still names this operation.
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

mod build;
mod install;
mod lengths;
mod op;
mod receipt;
mod repack;
mod run;
mod space;
mod staged;
mod types;
mod values;
pub(crate) mod verify;
pub(crate) mod visit;
mod window;

pub use build::{peak_temp_bytes, source_mmap, SRC_MMAP_BYTES};
pub use lengths::PackLengths;
pub use op::{compact_op_status, CompactOpStatus};
pub use receipt::receipt;
pub use repack::Rewritten;
pub use space::{reserve, trim};
pub use staged::{PackScan, StagedLocators};
pub use types::{db_error, io_error};
pub use values::verify as verify_inode_blocks;
pub use window::{staged_windows, windows, Window, GAP_BYTES, WINDOW_BYTES};
