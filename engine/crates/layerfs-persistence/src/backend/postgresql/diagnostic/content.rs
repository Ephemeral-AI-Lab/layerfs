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

impl crate::PostgresHandles {
    /// Check the external half of a Hybrid Store under the same read fence as the catalog.
    pub fn verify_payloads(&self, options: Options<'_>) -> Result<(), PersistenceError> {
        self.storage.session.run_observed(false, |tx| {
            let Some(store) = tx.blobs else { return Ok(()) };
            let mut last = 0i64;
            loop {
                options.check()?;
                let page = tx.query(
                    "SELECT pack_id,domain,digest,length,directory,record_index, (body IS NULL)::int::bigint FROM pack
                     WHERE domain=1 AND pack_id>$1 ORDER BY pack_id LIMIT 64",
                    vec![crate::backend::seam::Param::I64(last)],
                )?;
                if page.is_empty() {
                    return Ok(());
                }
                for row in page {
                    options.check()?;
                    if row.get::<i64>(6)? != 1 {return Err(PersistenceError::Malformed);}
                    last = row.get(0)?;
                    let digest:Vec<u8> = row.get(2)?;
                    let info = pack_info(last,row.get(1)?,&digest,row.get(3)?)?;
                    external(store, info, row.get(4)?, row.get(5)?)?;
                }
            }
        })
    }
}

fn external(
    store: &super::super::blobs::Blobs,
    info: layerfs_storage::location::PackInfo,
    directory: Vec<u8>,
    index: Vec<u8>,
) -> Result<PersistedPack, PersistenceError> {
    let pack = store.whole(info)?;
    let header = layerfs_storage::pack::layout::parse_header(pack.body())
        .map_err(|_| PersistenceError::Malformed)?;
    if directory.len() != header.body_offset
        || !pack.body().starts_with(&directory)
        || super::super::blob_index::encode(pack.body())?.as_ref() != Some(&index)
    {
        return Err(PersistenceError::Malformed);
    }
    Ok(pack)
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
         AND octet_length(p.body)=p.length THEN p.body END,p.directory,p.body IS NULL,{} \
         FROM unnest($1::bigint[],$2::bigint[]) q(id,length) JOIN {}.pack p ON p.pack_id=q.id ORDER BY p.pack_id",
        if tx.blobs.is_some(){"p.record_index"}else{"NULL::bytea"},tx.schema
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
            if let Some(store) = tx
                .blobs
                .filter(|_| info.domain == layerfs_storage::location::PackDomain::Payload)
            {
                let directory: Vec<u8> = row.try_get(5).map_err(|e| rows::error(&e))?;
                if !row.try_get::<_, bool>(6).map_err(|e| rows::error(&e))? {
                    return Err(PersistenceError::Malformed);
                }
                let index: Vec<u8> = row.try_get(7).map_err(|e| rows::error(&e))?;
                return external(store, info, directory, index);
            }
            PersistedPack::authenticate(info, body.ok_or(BackendError::Integrity)?)
        })();
        found.insert(id, pack);
    }
    ids.into_iter()
        .map(|id| found.remove(&id).unwrap_or(Err(PersistenceError::Missing)))
        .collect()
}
