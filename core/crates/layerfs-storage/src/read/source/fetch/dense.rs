//! Dense whole-pack batch acquisition.
use super::*;

impl Fetch {
    /// Batches >=2 densely demanded uncached packs into one `read_packs` call.
    pub(crate) fn dense_whole_packs(
        &self,
        cohort: &[ObjectLocation],
        packs: &mut crate::encoding::PackCache,
    ) -> StorageResult<()> {
        if self.metadata.whole_pack_bytes() > crate::port::PACK_READ_PREFIX_BYTES {
            return Ok(());
        }
        let mut per_pack: BTreeMap<i64, usize> = BTreeMap::new();
        let mut seen_records: BTreeSet<(i64, usize, usize)> = BTreeSet::new();
        for row in cohort {
            if seen_records.insert((row.pack_id, row.group_number, row.record_number)) {
                let entry = per_pack.entry(row.pack_id).or_insert(0);
                *entry = entry.saturating_add(row.canonical_length);
            }
        }
        if per_pack.len() < 2 {
            return Ok(());
        }
        let mut reserved = Vec::new();
        let mut wanted = Vec::new();
        let mut bytes = 0usize;
        {
            let descriptors = self.descriptors.borrow();
            for (id, demand_bytes) in per_pack {
                let Some(info) = descriptors.get(&id) else {
                    continue;
                };
                if info.length > crate::policy::PACK_LIMIT
                    || demand_bytes < info.length.div_ceil(2)
                    || bytes + info.length > DEPENDENCY_PACK_CACHE_BYTES
                {
                    continue;
                }
                if packs.has_any_entry(id) {
                    if packs.contains_key(&id) {
                        bytes += info.length;
                        reserved.push((id, info.length));
                    }
                    continue;
                }
                bytes += info.length;
                reserved.push((id, info.length));
                wanted.push(id);
            }
        }
        if wanted.len() < 2 || bytes < crate::policy::PACK_LIMIT {
            return Ok(());
        }
        packs.reserve(&reserved)?;
        self.metadata_packs(&wanted, packs)
    }
}
