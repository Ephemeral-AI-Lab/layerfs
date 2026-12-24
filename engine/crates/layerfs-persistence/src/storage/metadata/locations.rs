//! Common locator cardinality/identity bounds, checked around the backend read.
use crate::backend::Mechanics;
use layerfs_content::ObjectId;
use layerfs_storage::{location::LocatedObject, policy, port::PersistenceError};
pub(crate) fn read<T: Mechanics + ?Sized>(
    tx: &T,
    ids: &[ObjectId],
    out: &mut Vec<LocatedObject>,
) -> Result<(), PersistenceError> {
    if ids.len() > policy::READ_OBJECT_LIMIT {
        return Err(PersistenceError::Malformed);
    }
    tx.locate(ids, out)?;
    let mut demanded = ids.to_vec();
    demanded.sort_unstable();
    let mut answered = vec![false; demanded.len()];
    for row in out {
        let l = row.location;
        let place = demanded.partition_point(|id| *id < l.object_id);
        if demanded.get(place) != Some(&l.object_id)
            || std::mem::replace(&mut answered[place], true)
            || l.pack_id != row.pack.pack_id
            || l.canonical_length == 0
            || l.canonical_length > policy::CANONICAL_LIMIT
            || l.group_number >= policy::GROUP_COUNT_LIMIT
            || l.record_number >= policy::RECORD_COUNT_LIMIT
        {
            return Err(PersistenceError::Malformed);
        }
    }
    Ok(())
}
