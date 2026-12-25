//! The refusals of a chain that is too long or too heavy, in one place.
//!
//! A reader that walks the records takes no such chain. A Save that only looks
//! for a base takes it as no candidate and stores the object whole, or starts
//! again at the root of that chain (#1439): an earlier build can have left one,
//! and a Commit that meets it must not be refused each time it is made. What
//! else a walk meets (a cycle, another role or identity, a record that cannot
//! be read) is damage, and stays the Save's failure. A base that is not stored
//! fails a page, and a leaf beside another one; a file, a chunk or a lone leaf
//! takes such a candidate as not stored (`DepthCache::cost_of`). Below a limit
//! nothing is looked at: the chain is not used.
use crate::error::{StorageError, StorageResult};

/// A count of a stored chain passed the longest one any policy allows.
pub(crate) const COUNT_DEPTH: &str = "stored dependency chain depth";
/// A payload chain is longer than its role's cap.
pub(crate) const PAYLOAD_DEPTH: &str = "dependency chain depth";
/// A payload chain is over its canonical budget.
pub(crate) const PAYLOAD_CANONICAL: &str = "dependency canonical work";
/// A payload chain is over its encoded budget.
pub(crate) const PAYLOAD_ENCODED: &str = "dependency encoded work";
/// A program page's chain is longer than the metadata cap.
pub(crate) const PAGE_DEPTH: &str = "branch chain depth";
/// A program page's chain is over a metadata budget.
pub(crate) const PAGE_WORK: &str = "branch chain work";
/// An inode leaf's chain is longer than the metadata cap.
pub(crate) const LEAF_DEPTH: &str = "pooled chain depth";
/// An inode leaf's chain is over a metadata budget.
pub(crate) const LEAF_WORK: &str = "pooled chain work";
/// A fetch of chains ahead passed the longest one any policy allows.
pub(crate) const FETCH_DEPTH: &str = "prefetch dependency depth";

const TOO_MUCH: [&str; 9] = [
    COUNT_DEPTH,
    PAYLOAD_DEPTH,
    PAYLOAD_CANONICAL,
    PAYLOAD_ENCODED,
    PAGE_DEPTH,
    PAGE_WORK,
    LEAF_DEPTH,
    LEAF_WORK,
    FETCH_DEPTH,
];

/// What a selection's walk of a stored chain found, `None` where the chain is
/// too long or too heavy.
pub(crate) fn within<T>(walk: StorageResult<T>) -> StorageResult<Option<T>> {
    match walk {
        Err(StorageError::Integrity(reason)) if TOO_MUCH.contains(&reason) => Ok(None),
        walk => walk.map(Some),
    }
}
