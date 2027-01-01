//! Locates whose reply brings bytes along: whole packs, admitted here, and
//! for a read the groups of its chunks (`arriving.rs`).
use super::{super::Fetch, arriving::Carried};
use crate::{
    encoding::PackCache,
    location::{LocatedChains, LocatedObject, ObjectLocation, PackDomain, PackInfo},
    pack::layout::{VERSION_ORDINARY_PAGES, VERSION_ORDINARY_SIZED},
    policy::{located_group_bytes, GROUP_TARGET, PACK_LIMIT},
    port::{GroupTaker, PersistedPack},
    save::select::counters::PortWait,
    StorageError, StorageResult,
};
use layerfs_content::{ObjectId, ObjectRole};
use std::collections::{BTreeMap, BTreeSet};

/// What a joined locate answers: rows, chains, and the packs sent along.
pub(super) type Answer<'a> = (
    &'a mut Vec<LocatedObject>,
    &'a mut LocatedChains,
    &'a mut Vec<PersistedPack>,
);

/// Adds to what a read is about to locate its `located` chunks whose groups
/// `packs` does not hold, when the reply can carry them all: then no group
/// read follows. With no other object `missing`, a group read is the cheaper
/// way.
pub(super) fn locate_again(
    mut located: Vec<ObjectLocation>,
    packs: &PackCache,
    missing: &mut BTreeSet<ObjectId>,
) {
    located.retain(|at| packs.held(at.pack_id, at.group_number).is_none());
    let groups: BTreeSet<_> = (located.iter())
        .map(|at| (at.pack_id, at.group_number))
        .collect();
    let carried = located_group_bytes(missing.len() + located.len());
    if !missing.is_empty() && groups.len() * GROUP_TARGET <= carried {
        missing.extend(located.iter().map(|at| at.object_id));
    }
}

impl Fetch {
    /// Locates `page` into `answer` with the packs the Store sends along. For
    /// a read (`all_domains`), also rebuilds the objects `carried` takes.
    pub(super) fn locate_joined(
        &self,
        page: &[ObjectId],
        packs: &mut PackCache,
        all_domains: bool,
        carried: Option<&mut Carried<'_>>,
        (rows, chains, bodies): Answer<'_>,
    ) -> StorageResult<()> {
        self.note_locate(page.len());
        // The Store packs `published_has` serves (published metadata bodies
        // and kept own packs) are named resident: the Store sends none of
        // them, and `admit_joined_packs` refuses one. Held bodies are not in
        // the Store yet; no row names them.
        let own = match self.serve_published.get() {
            true => self.own_ids(),
            false => Vec::new(),
        };
        let resident: BTreeSet<_> = packs
            .resident_ids()
            .chain(self.published.borrow().ids())
            .chain(own)
            .collect();
        let resident: Vec<_> = resident.into_iter().collect();
        let port = &self.metadata;
        let (held, mut came): (Vec<_>, _) = (packs.chunk_groups().collect(), Vec::new());
        let groups = carried.is_some().then_some(GroupTaker {
            held: &held,
            groups: &mut came,
        });
        self.waited(PortWait::Locate, || match all_domains {
            true => {
                port.locate_chains_with_all_packs(page, &resident, rows, chains, bodies, groups)
            }
            false => port.locate_chains_with_packs(page, &resident, rows, chains, bodies),
        })?;
        if let Some(carried) = carried {
            self.rebuild_carried(page, rows, &resident, came, packs, carried)?;
        }
        if (bodies.iter()).any(|body| resident.binary_search(&body.info().pack_id).is_ok()) {
            return Err(StorageError::Integrity(
                "joined read returned resident pack",
            ));
        }
        self.note(|c| c.joined_pack_locates += 1);
        Ok(())
    }
    pub(super) fn admit_joined_packs(
        &self,
        packs: &mut PackCache,
        rows: &[LocatedObject],
        bodies: Vec<PersistedPack>,
        all_domains: bool,
    ) -> StorageResult<()> {
        let bad = || StorageError::Integrity("joined locator pack reply");
        let mut demand: BTreeMap<i64, (Option<PackInfo>, BTreeSet<usize>)> = BTreeMap::new();
        for row in rows.iter().filter(|row| {
            all_domains
                || matches!(
                    row.location.role,
                    ObjectRole::InodeLeaf
                        | ObjectRole::InodeBranch
                        | ObjectRole::DirectoryLeaf
                        | ObjectRole::DirectoryBranch
                )
        }) {
            let (info, groups) = demand.entry(row.pack.pack_id).or_default();
            if info.replace(row.pack).is_some_and(|old| old != row.pack) {
                return Err(bad());
            }
            groups.insert(row.location.group_number);
        }
        let mut returned = BTreeSet::new();
        let mut total = 0;
        for body in &bodies {
            let info = body.info();
            total += info.length;
            let (expected, _) = demand.get(&info.pack_id).ok_or_else(bad)?;
            let version = body
                .body()
                .get(8..12)
                .and_then(|bytes| bytes.try_into().ok())
                .map(u32::from_le_bytes);
            let domain_ok = match all_domains {
                false => info.domain == PackDomain::Metadata,
                true => matches!(info.domain, PackDomain::Metadata | PackDomain::Payload),
            };
            if *expected != Some(info)
                || !domain_ok
                || !matches!(
                    version,
                    Some(VERSION_ORDINARY_SIZED | VERSION_ORDINARY_PAGES)
                )
                || self.published_has(info.pack_id)
                || !returned.insert(info.pack_id)
                || total > PACK_LIMIT
            {
                return Err(bad());
            }
        }
        for body in bodies {
            let (info, body) = body.into_parts();
            let (_, groups) = demand.remove(&info.pack_id).ok_or_else(bad)?;
            let acquisition = self.whole_reply(true, "joined locator pack reply", info, body)?;
            packs.admit_groups(self, info.pack_id, &groups, &[], acquisition)?;
            self.note(|c| {
                c.joined_packs += 1;
                c.joined_pack_bytes += info.length as u64;
                c.pack_read_bytes += info.length as u64;
                c.pack_misses += 1;
            });
        }
        Ok(())
    }
}
