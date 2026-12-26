//! A batch is inert until the catalog swap commits. AccessShare on pack
//! spans every remote read. The swap and Store-wide mount admission fence
//! therefore drain readers before any retired key can be deleted.
use super::op::stage;
use crate::backend::{
    postgresql::session::{connection::Session, transaction::Transaction},
    seam::Param,
};
use layerfs_history::error::{HistoryError, HistoryResult};
use std::sync::Arc;

pub(super) fn prepare(session: &Arc<Session>, scratch: &str, op: &[u8; 16]) -> HistoryResult<()> {
    if session.settings.blobs.is_none() {
        return Ok(());
    }
    stage(session, |tx| {
        tx.query(
            "INSERT INTO gc_blob_retirement_batch(op_id) VALUES ($1)",
            vec![Param::Bytes(op.to_vec())],
        )?;
        tx.batch(&format!(
            "INSERT INTO {scratch}.object_delta_base
             SELECT e.* FROM object_delta_base e JOIN {scratch}.object_location o USING(object_id);
             ALTER TABLE {scratch}.object_delta_base
             ADD PRIMARY KEY(object_id),
             ADD FOREIGN KEY(object_id) REFERENCES {scratch}.object_location(object_id) ON DELETE CASCADE;"
        ))?;
        Ok(())
    })?;
    let mut last = 0i64;
    loop {
        let next = stage(session, |tx| {
            let sql = format!(
                "WITH page AS MATERIALIZED (
                     SELECT pack_id,digest FROM pack WHERE domain=1 AND pack_id>$1
                     ORDER BY pack_id LIMIT 1024
                 ), staged AS (
                     INSERT INTO gc_blob_retirement_item(op_id,pack_id,digest)
                     SELECT $2,p.pack_id,p.digest FROM page p
                     WHERE NOT EXISTS (SELECT FROM {scratch}.pack k WHERE k.pack_id=p.pack_id)
                 )
                 SELECT max(pack_id) FROM page"
            );
            let rows = tx.query(&sql, vec![Param::I64(last), Param::Bytes(op.to_vec())])?;
            Ok(rows[0].get::<Option<i64>>(0)?)
        })?;
        let Some(end) = next else { break };
        last = end;
    }
    Ok(())
}
pub(super) fn activate(tx: &Transaction<'_>, op: &[u8; 16], generation: i64) -> HistoryResult<()> {
    let updated = tx.query(
        "UPDATE gc_blob_retirement_batch SET state=1,retired_generation=$1
         WHERE op_id=$2 AND state=0 RETURNING 1",
        vec![Param::I64(generation), Param::Bytes(op.to_vec())],
    )?;
    if updated.len() != 1 {
        return Err(HistoryError::Integrity("missing staged retirement"));
    }
    Ok(())
}

// Run after committed swap or under the next exclusive compactor after
// resolving any leftover operation. A crash after DELETE leaves the exact
// key in the ledger. Missing on the next explicit compact is success.
pub(super) fn drain(session: &Arc<Session>) -> HistoryResult<()> {
    let Some(store) = &session.settings.blobs else {
        return Ok(());
    };
    stage(session, |tx| {
        tx.batch("UPDATE gc_blob_retirement_batch SET retired_at=clock_timestamp() WHERE state=1 AND retired_at IS NULL")?;
        Ok(())
    })?;
    loop {
        let batch = stage(session, |tx| {
            let mut eligible = tx.query(
                "SELECT b.op_id,b.state::bigint
                 FROM gc_blob_retirement_batch b,history_meta h,store_policy p
                 WHERE (b.state=0 AND NOT EXISTS(SELECT FROM gc_op WHERE op_id=b.op_id))
                    OR (b.state=1 AND b.retired_generation<=h.catalog_incarnation
                        AND p.blob_retention_seconds>=0
                        AND clock_timestamp()>=b.retired_at+p.blob_retention_seconds*interval '1 second')
                 ORDER BY b.op_id LIMIT 1",
                vec![],
            )?;
            Ok(eligible.pop())
        })?;
        let Some(row) = batch else { return Ok(()) };
        let op: Vec<u8> = row.get(0)?;
        let active = row.get::<i64>(1)? == 1;
        loop {
            let items = stage(session, |tx| {
                Ok(tx.query(
                    "SELECT pack_id,digest,replacement_digest FROM gc_blob_retirement_item
                     WHERE op_id=$1 ORDER BY pack_id LIMIT 128",
                    vec![Param::Bytes(op.clone())],
                )?)
            })?;
            if items.is_empty() {
                break;
            }
            let mut ids = Vec::new();
            for item in items {
                let id: i64 = item.get(0)?;
                let digest = if active {
                    Some(item.get::<Vec<u8>>(1)?)
                } else {
                    item.get::<Option<Vec<u8>>>(2)?
                };
                if let Some(digest) = digest {
                    store
                        .delete(id, &digest)
                        .map_err(|_| HistoryError::ContinuityUnavailable)?;
                }
                ids.push(id);
            }
            stage(session, |tx| {
                tx.typed(
                    "DELETE FROM gc_blob_retirement_item WHERE op_id=$1 AND pack_id=ANY($2::bigint[])",
                    &[&op,&ids],
                    16+8*ids.len() as u64,
                )?;
                Ok(())
            })?;
        }
        stage(session, |tx| {
            tx.query(
                "UPDATE gc_blob_retirement_batch SET state=2 WHERE op_id=$1",
                vec![Param::Bytes(op.clone())],
            )?;
            Ok(())
        })?;
    }
}
