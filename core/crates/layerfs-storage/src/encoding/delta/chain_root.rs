//! The root of a stored chain, where a delta whose named base is at a limit
//! starts again (#89): for files and chunks (`select.rs`) and for pages
//! (`program_page.rs`).
use crate::encoding::codec::DecompressionWorkspace;
use crate::encoding::delta::read::ChainBases;
use crate::encoding::limits;
use crate::error::{StorageError, StorageResult};
use crate::location::{ObjectLocation, Source};
use layerfs_content::{ObjectId, MAXIMUM_DELTA_MAX_DEPTH};

/// Location of the FULL record at the bottom of `id`'s stored chain; `None` when
/// it is no base. A record names its base by id, and the walk may have found the
/// root as another writer stored it while the source's caller made that object
/// too and has not sealed it: such an id has no location (`Source::location`).
///
/// The walk follows the bases the stored records name, as a read does, up to the
/// profile maximum (`limits::COUNT_DEPTH`); a cycle within it, or another role,
/// is corrupt.
pub(super) fn chain_root(
    connection: &dyn Source,
    packs: &mut crate::encoding::PackCache,
    workspace: &mut DecompressionWorkspace,
    id: ObjectId,
) -> StorageResult<Option<ObjectLocation>> {
    let mut bases = ChainBases::new(packs);
    let mut location = connection
        .location(id, i64::MAX)?
        .ok_or(StorageError::Integrity("selected base is not stored"))?;
    let mut met = vec![id];
    for _ in 0..=MAXIMUM_DELTA_MAX_DEPTH {
        let Some(base) = bases.base_of(connection, workspace, &location)? else {
            let root = connection.location(location.object_id, i64::MAX)?;
            return Ok(root.map(|_| location));
        };
        // Before the bound below: a cycle is damage, not a long chain.
        if met.contains(&base) {
            return Err(StorageError::Integrity("dependency cycle"));
        }
        met.push(base);
        let next = connection
            .chain_base(&location, base, i64::MAX)?
            .ok_or(StorageError::ObjectMissing(base))?;
        if next.role != location.role {
            return Err(StorageError::Integrity("dependency role"));
        }
        location = next;
    }
    Err(StorageError::Integrity(limits::COUNT_DEPTH))
}
