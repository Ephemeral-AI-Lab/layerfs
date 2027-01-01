//! Final typed inode records and tombstones straight into inline leaves.
//!
//! A change row is a typed final value or an absence. There is no intermediate
//! inode-record object, no synthetic identity and no encode/store/reread cycle:
//! the sorted engine writes the same 73-byte value C2 pools.

use crate::error::ContentResult;
use crate::filesystem::objects::FilesystemObjects;
use crate::filesystem::tree::pages::finish::apply_inode_changes;
use crate::filesystem::tree::pages::page::MAXIMUM_SCRATCH_BYTES;
use crate::filesystem::tree::pages::SortedWork;
use crate::object::inode_leaf::InodeValue;
use crate::object::ObjectId;

/// Applies strictly sorted unique final inode changes to an optional base table.
pub fn apply_inode_values(
    objects: &mut FilesystemObjects<'_>,
    base: Option<ObjectId>,
    changes: impl Iterator<Item = ContentResult<(u64, Option<InodeValue>)>>,
    scratch_limit: usize,
) -> ContentResult<(ObjectId, SortedWork)> {
    apply_inode_changes(objects, base, changes, scratch_limit)
}

/// Builds a complete inode table from strictly sorted typed values.
pub fn build_table(
    objects: &mut FilesystemObjects<'_>,
    rows: impl Iterator<Item = ContentResult<(u64, InodeValue)>>,
) -> ContentResult<(ObjectId, SortedWork)> {
    apply_inode_values(
        objects,
        None,
        rows.map(|row| row.map(|(serial, value)| (serial, Some(value)))),
        MAXIMUM_SCRATCH_BYTES,
    )
}
