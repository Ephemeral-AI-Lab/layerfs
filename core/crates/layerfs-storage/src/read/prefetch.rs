//! Dependency locations acquired level by level before canonical reconstruction.

use super::{
    objects::{call_failure, duplicate},
    Fetch,
};
use crate::{
    encoding::{codec::DecompressionWorkspace, delta::read::stored_base, limits, GroupCache},
    error::{StorageError, StorageResult},
    location::{ObjectLocation, Source},
};
use layerfs_content::ObjectId;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

/// The roots whose chains failed in per-object mode, by position in
/// `roots`, each with the failure its chain met first.
pub(crate) type ChainFailures = Vec<(usize, StorageError)>;

/// Fail fast unless EACH is set (#818 H5). In per-object mode, a failure
/// of one unit (a pack's acquisition, a record's base,
/// an absent base, a chain past the depth bound) ends the chains through
/// that unit and is returned for every root whose chain reaches it, the
/// first such unit along each chain, which is where that root's own walk
/// fails; the other chains go on. Within a per-object demand
/// ([`Fetch::per_object`]) a pack refused there, by a group read or an
/// acquisition, is not acquired again. A failed call over the level's units
/// (its group read and its locate) and a session or transport failure fail
/// the call.
pub(crate) fn walk<const EACH: bool>(
    source: &Fetch,
    roots: &[ObjectLocation],
    packs: &mut crate::encoding::PackCache,
    workspace: &mut DecompressionWorkspace,
    groups: &mut GroupCache,
) -> StorageResult<(crate::encoding::pool::PoolReadCounters, ChainFailures)> {
    let mut frontier = Cow::Borrowed(roots);
    let mut needed = Vec::new();
    let mut visited = BTreeSet::new();
    // Each walked element's base and each failed element's failure: at most
    // one entry per visited element, as `visited`.
    let mut bases = BTreeMap::new();
    let mut failed = BTreeMap::new();
    let mut pooled = crate::encoding::pool::PoolReadCounters::default();
    for level in 0..=layerfs_content::MAXIMUM_DELTA_MAX_DEPTH {
        if frontier.is_empty() {
            break;
        }
        source.prefetch_groups(&frontier, packs)?;
        // Read cohorts are ordered already. Save and later levels need not be.
        let key = crate::encoding::delta::read::locator_key;
        if !frontier.is_sorted_by_key(key) {
            frontier.to_mut().sort_unstable_by_key(key);
        }
        // Each base to walk next, and a record that names it.
        let mut next = BTreeMap::new();
        let mut edges = Vec::new();
        let mut decodes = 0;
        for run in frontier.chunk_by(|a, b| a.pack_id == b.pack_id) {
            let id = run[0].pack_id;
            needed.clear();
            needed.extend(
                run.chunk_by(|a, b| a.group_number == b.group_number)
                    .map(|group| group[0].group_number),
            );
            let acquired = match EACH.then(|| source.refused_pack(id)).flatten() {
                Some(error) => Err(error),
                None => packs.acquire_groups(source, id, &needed).map(drop),
            };
            if let Err(error) = acquired {
                if !EACH || call_failure(&error) {
                    return Err(error);
                }
                for location in run {
                    if visited.insert(location.object_id) {
                        failed.insert(location.object_id, duplicate(&error));
                    }
                }
                source.refuse(id, error);
                continue;
            }
            for location in run {
                if !visited.insert(location.object_id) {
                    continue;
                }
                let before = decodes;
                let unhinted = level == 0 && !source.has_hint(location.object_id);
                let base =
                    match stored_base(source, packs, groups, workspace, &mut decodes, location) {
                        Ok(base) => base,
                        Err(error) if !EACH || call_failure(&error) => return Err(error),
                        Err(error) => {
                            failed.insert(location.object_id, error);
                            continue;
                        }
                    };
                if unhinted && base.is_some() {
                    source.note(|c| c.chain_unhinted_roots += 1);
                }
                if let Some(base) = base {
                    edges.push((location, base));
                    next.insert(base, location);
                    if EACH {
                        bases.insert(location.object_id, base);
                    }
                }
                if location.role == layerfs_content::ObjectRole::InodeLeaf && decodes > before {
                    pooled.physical_group_decodes += decodes - before;
                    pooled.physical_group_decoded_bytes += groups
                        .get(location.pack_id, location.group_number)
                        .ok_or(StorageError::Integrity("prefetch decoded group"))?
                        .len() as u64;
                }
            }
        }
        source.note(|c| c.prefetch_group_decodes += decodes);
        let mut ids: Vec<ObjectId> = next.keys().copied().collect();
        ids.extend(source.chain_ahead(&ids, &edges, packs, groups, workspace));
        drop(edges);
        source.locate(&ids)?;
        drop(ids);
        let mut following = Vec::new();
        for (id, child) in next {
            if visited.contains(&id) {
                continue;
            }
            if EACH {
                if let Some(error) = source.unpacked(id) {
                    visited.insert(id);
                    failed.insert(id, error);
                    continue;
                }
            }
            match source.chain_base(child, id, i64::MAX)? {
                Some(location) => following.push(location),
                None if !EACH => return Err(StorageError::ObjectMissing(id)),
                None => {
                    visited.insert(id);
                    failed.insert(id, StorageError::ObjectMissing(id));
                }
            }
        }
        frontier = Cow::Owned(following);
    }
    if !EACH && !frontier.is_empty() {
        return Err(StorageError::Integrity(limits::FETCH_DEPTH));
    }
    for location in frontier.iter() {
        if visited.insert(location.object_id) {
            failed.insert(
                location.object_id,
                StorageError::Integrity(limits::FETCH_DEPTH),
            );
        }
    }
    let mut outcomes = Vec::new();
    if failed.is_empty() {
        return Ok((pooled, outcomes));
    }
    for (at, root) in roots.iter().enumerate() {
        let mut id = root.object_id;
        // The root, its bases to the depth bound, and the element past it.
        for _ in 0..=layerfs_content::MAXIMUM_DELTA_MAX_DEPTH + 1 {
            if let Some(error) = failed.get(&id) {
                outcomes.push((at, duplicate(error)));
                break;
            }
            match bases.get(&id) {
                Some(base) => id = *base,
                None => break,
            }
        }
    }
    Ok((pooled, outcomes))
}

pub(crate) fn chains(
    source: &Fetch,
    roots: &[ObjectLocation],
    packs: &mut crate::encoding::PackCache,
    workspace: &mut DecompressionWorkspace,
    groups: &mut GroupCache,
) -> StorageResult<crate::encoding::pool::PoolReadCounters> {
    walk::<false>(source, roots, packs, workspace, groups).map(|(pooled, _)| pooled)
}
