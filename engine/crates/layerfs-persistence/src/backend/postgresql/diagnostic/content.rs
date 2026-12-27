//! Batched whole-pack acquisition for the observational snapshot.
use crate::{
    backend::{
        error::BackendError,
        postgresql::session::{rows, transaction::Transaction},
        seam::pack_info,
    },
    diagnostic::{
        reader::{PackRequest, PackResults, PACK_BYTES},
        Options,
    },
};
use layerfs_storage::{
    policy,
    port::{PersistedPack, PersistenceError},
};
use std::collections::BTreeMap;

pub(crate) fn packs(
    tx: &Transaction<'_>,
    requests: &[PackRequest],
    options: Options<'_>,
) -> PackResults {
    if let Err(error) = options.check() {
        return vec![Err(error.into()); requests.len()];
    }
    if requests.is_empty() {
        return Vec::new();
    }
    let [(id, 0)] = requests else {
        return batch(tx, requests);
    };
    // A dependency discovered by the decoder has no staged descriptor.
    crate::diagnostic::reader::packs_one_at_a_time(tx, &[(*id, 0)], options)
}

fn batch(tx: &Transaction<'_>, requests: &[PackRequest]) -> PackResults {
    let ids: Vec<_> = requests.iter().map(|&(id, _)| id).collect();
    let lengths: Vec<_> = requests.iter().map(|&(_, length)| length as i64).collect();
    let singleton = policy::SINGLETON_PACK_LIMIT as i64;
    let budget = PACK_BYTES as i64;
    // Suppress unsafe bodies per row, so one damaged descriptor never
    // suppresses the valid neighbors in the flight.
    let sql = format!(
        "SELECT p.pack_id,p.domain,CASE WHEN octet_length(p.digest)=32 THEN p.digest END,p.length,\
         CASE WHEN p.length = q.length AND p.length BETWEEN 32 AND $3 AND \
         ($4::bigint >= (SELECT COALESCE(sum(n),0) FROM unnest($2::bigint[]) t(n)) OR cardinality($1::bigint[])=1) \
         AND octet_length(p.body)=p.length THEN p.body END \
         FROM unnest($1::bigint[],$2::bigint[]) q(id,length) JOIN {}.pack p ON p.pack_id=q.id ORDER BY p.pack_id",
        tx.schema
    );
    let rows = match tx.typed(
        &sql,
        &[&ids, &lengths, &singleton, &budget],
        (ids.len() * 16 + 16) as u64,
    ) {
        Ok(rows) => rows,
        Err(error) => return vec![Err(error.into()); requests.len()],
    };
    let mut found = BTreeMap::new();
    for row in rows {
        let Ok(id) = row.try_get::<_, i64>(0) else {
            return vec![Err(PersistenceError::Malformed); requests.len()];
        };
        let pack = (|| {
            let record = rows::record_first(&row, 4)?;
            let info = pack_info(
                id,
                record.get(1)?,
                &record.get::<Vec<u8>>(2)?,
                record.get(3)?,
            )?;
            let body: Option<Vec<u8>> = row.try_get(4).map_err(|e| rows::error(&e))?;
            PersistedPack::authenticate(info, body.ok_or(BackendError::Integrity)?)
        })();
        found.insert(id, pack);
    }
    ids.into_iter()
        .map(|id| found.remove(&id).unwrap_or(Err(PersistenceError::Missing)))
        .collect()
}
