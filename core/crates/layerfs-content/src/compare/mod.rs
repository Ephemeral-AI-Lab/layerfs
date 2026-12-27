//! Comparison of immutable roots and bounded texts.
//!
//! Entry module: declarations and re-exports only.

pub mod across;
mod ahead;
pub mod bound;
pub mod bytes;
pub mod changes;
mod climb;
pub mod memo;
pub mod named;
pub mod pages;
pub mod text;
pub mod tree;

pub use across::{AcrossWork, DirectoryMemo, PathAcross, PathAnswer, VersionPath};
pub use ahead::below;
pub use bound::{checked_bindings, walked_bindings, Bindings};
pub use bytes::{same_content, same_file_bytes, same_file_bytes_within};
pub use changes::{BindingHints, ChangeWalk, Pair, Plan, MAXIMUM_CHANGED};
pub use memo::{Memo, MEMO_PAGES};
pub use named::{name_from_hints, NamingWork};
pub use pages::DifferenceWork;
pub use text::{
    as_text, diff_exact, line_diff, lines, match_lines, DiffLine, LineOp, MAXIMUM_DIFF_CELLS,
    MAXIMUM_TEXT_BYTES,
};
pub use tree::{
    binding_changes, directory_bindings, inode_changes, inode_differences, list_directory,
    listing_changes, locate, new_bindings, root_changes, same_value, subtree, ChangeKind,
    ChangedDirectories, ChangedDirectory, EntryFacts, PathChange, RootChanges, TreeTable,
    DIRECTORY_WINDOW,
};
