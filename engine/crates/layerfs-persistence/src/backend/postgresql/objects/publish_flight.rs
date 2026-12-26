//! One fenced PostgreSQL flight for an eligible captured Save registration.
use super::super::session::{
    attempt::nonce,
    connection::Session,
    pipeline::{Refusal, Reply, Request},
    profile::barrier_leftover,
};
use crate::backend::error::BackendError;
use crate::history::Fused;
use layerfs_content::ObjectId;
use layerfs_history::error::HistoryError;
use layerfs_storage::{
    location::PackDomain,
    port::{Publication, Published, PublishedPack},
};
use postgres::{error::SqlState, types::ToSql};
use std::{
    collections::{BTreeSet, HashMap},
    sync::atomic::Ordering,
};

/// The pack bytes that may be copied into one typed request. Catalog arrays
/// are independently bounded by the existing publication row limit.
const PACK_BYTES: usize = 4 * 1024 * 1024;

/// [`run_ordered`] takes any validated batch (at most the publication
/// bytes): its packs go out as several statements, each at most
/// `STATEMENT_PACK_BYTES`, so a wave of large packs uploads before its turn
/// to commit too, instead of uploading on the COPY path once it is (#342).
pub(crate) fn eligible_ordered(session: &Session) -> Result<bool, BackendError> {
    Ok(session.incarnation.load(Ordering::SeqCst) != 0 && !session.admission.held_by_caller()?)
}

pub(crate) fn eligible(session: &Session, batch: &Publication) -> Result<bool, BackendError> {
    Ok(batch
        .packs
        .iter()
        .map(|pack| pack.body().len())
        .sum::<usize>()
        <= PACK_BYTES
        && session.incarnation.load(Ordering::SeqCst) != 0
        && !session.admission.held_by_caller()?)
}

/// Uploads pack bodies before acquiring the existing lane. The final COMMIT
/// remains its own request in the same flight, so it closes an aborted
/// transaction even when the preceding assertion fails.
pub(crate) fn run(session: &Session, batch: &Publication) -> Result<Published, BackendError> {
    send(session, batch, false)
}

/// Uses the existing captured transport with ordinary held-tail custody.
pub(crate) fn run_tail(session: &Session, batch: &Publication) -> Result<Published, BackendError> {
    send(session, batch, true)
}

fn send(
    session: &Session,
    batch: &Publication,
    held_tail: bool,
) -> Result<Published, BackendError> {
    let generation = session.incarnation.load(Ordering::SeqCst);
    let schema = session.settings.schema.as_str();
    let nonce = nonce();
    let begin = format!(
        "{}; SELECT CASE WHEN g IS NULL THEN (32768 + (g IS NULL)::int)::smallint::int \
         ELSE 1/(g={generation})::int END FROM \
         (SELECT (SELECT catalog_incarnation FROM {schema}.history_meta WHERE id=1) AS g) m; \
         SELECT set_config('layerfs.attempt','{nonce}',true)",
        session.settings.publish_begin()
    );
    let check = format!(
        "SELECT 1/(current_setting('layerfs.attempt',true) IS NOT DISTINCT FROM '{nonce}')::int"
    );
    let hybrid = session.settings.blobs.is_some();
    let pack_sql = pack_sql(hybrid).replace("{s}", schema);
    let row_sql = super::publish::rows_sql(ROWS, Some(schema), hybrid).replace("{s}", schema);
    // One pack statement per run of at most one ordinary pack's bytes, all
    // in this flight's round trip and transaction (`pack_statements`).
    let built = pack_statements(&batch.packs, hybrid).map_err(|_| BackendError::Integrity)?;
    let pack_params: Vec<Vec<&(dyn ToSql + Sync)>> = built
        .iter()
        .map(|(values, _)| {
            let mut params: Vec<&(dyn ToSql + Sync)> =
                values.iter().map(|value| &**value).collect();
            params.push(&nonce);
            params
        })
        .collect();
    // #389 stage D: both pack upload and locator registration are lock-free
    // (no `store_lane`; schema UNIQUE(object_id) + ON CONFLICT DO NOTHING
    // guarantees one locator per object_id), so they commit atomically in
    // one lock-free transaction (halving WAL syncs and eliminating orphan
    // packs on mid-flight disconnect).
    let mut requests = Vec::new();
    requests.push(Request::Simple(&begin));
    for ((_, pack_bytes), params) in built.iter().zip(&pack_params) {
        requests.push(Request::Statement {
            sql: &pack_sql,
            params,
            bytes: pack_bytes + nonce.len() as u64,
        });
    }

    let (row_values, row_bytes) = row_values(batch).map_err(|_| BackendError::Integrity)?;
    let allow_existing = true;
    let mut rows: Vec<&(dyn ToSql + Sync)> = row_values.iter().map(|value| &**value).collect();
    rows.extend([&nonce as &(dyn ToSql + Sync), &allow_existing]);
    let row_index = requests.len();
    requests.push(Request::Statement {
        sql: &row_sql,
        params: &rows,
        bytes: row_bytes + nonce.len() as u64 + 1,
    });
    let r5_guard = R5Guard::for_batch(batch);
    let clear_anc_sql = r5_clear_sql(schema);
    let clear_anc_params = r5_guard.as_ref().map(R5Guard::params);
    if let (Some(guard), Some(params)) = (&r5_guard, &clear_anc_params) {
        requests.push(Request::Statement {
            sql: &clear_anc_sql,
            params,
            bytes: guard.bytes(),
        });
    }
    requests.push(Request::Simple(&check));
    requests.push(Request::Simple("COMMIT"));
    let expected_replies = requests.len();

    let release = barrier_leftover(schema);
    let outcome = if session.upload_pool_enabled()
        && session.is_writer_busy()
        && !session.admission.held_by_caller()?
    {
        session.pipeline_on_upload(&requests, &release, |replies, trusted| {
            let verdict = if held_tail && !trusted {
                Err(BackendError::Unknown)
            } else {
                decide(batch, &replies, trusted, row_index, expected_replies)
            };
            let unknown = verdict == Err(BackendError::Unknown);
            (verdict, unknown)
        })?
    } else {
        session.pipeline_judged(&requests, &release, |replies, trusted| {
            let verdict = if held_tail && !trusted {
                Err(BackendError::Unknown)
            } else {
                decide(batch, &replies, trusted, row_index, expected_replies)
            };
            let unknown = verdict == Err(BackendError::Unknown);
            (verdict, unknown)
        })?
    };
    session.count_fused(outcome.is_ok());
    outcome
}

/// [`run`] as two flights of one transaction, on a publication peer (#342):
/// `BEGIN`, the fence and the pack bodies go out at once and leave the
/// transaction open; the lane, the rows and `COMMIT` go out only once
/// `after`, the previous wave's publication, answers that it committed. So
/// waves sent on several sessions upload together and commit in the order
/// they were sent, as one session would commit them. A previous wave that
/// did not commit, or whose outcome is unknown, rolls this one back before
/// its rows are sent (`Cancelled`: nothing of it applied).
pub(crate) fn run_ordered(
    session: &Session,
    batch: &Publication,
    after: Option<std::sync::mpsc::Receiver<bool>>,
) -> Result<Published, BackendError> {
    let generation = session.incarnation.load(Ordering::SeqCst);
    let schema = session.settings.schema.as_str();
    let nonce = nonce();
    let begin = format!(
        "{}; SELECT CASE WHEN g IS NULL THEN (32768 + (g IS NULL)::int)::smallint::int \
         ELSE 1/(g={generation})::int END FROM \
         (SELECT (SELECT catalog_incarnation FROM {schema}.history_meta WHERE id=1) AS g) m; \
         SELECT set_config('layerfs.attempt','{nonce}',true)",
        session.settings.publish_begin()
    );
    let check = format!(
        "SELECT 1/(current_setting('layerfs.attempt',true) IS NOT DISTINCT FROM '{nonce}')::int"
    );
    let hybrid = session.settings.blobs.is_some();
    let pack_sql = pack_sql(hybrid).replace("{s}", schema);
    let row_sql = super::publish::rows_sql(ROWS, Some(schema), hybrid).replace("{s}", schema);
    let built = pack_statements(&batch.packs, hybrid).map_err(|_| BackendError::Integrity)?;
    let pack_params: Vec<Vec<&(dyn ToSql + Sync)>> = built
        .iter()
        .map(|(values, _)| {
            let mut params: Vec<&(dyn ToSql + Sync)> =
                values.iter().map(|value| &**value).collect();
            params.push(&nonce);
            params
        })
        .collect();
    let mut upload = vec![Request::Simple(&begin)];
    for ((_, pack_bytes), params) in built.iter().zip(&pack_params) {
        upload.push(Request::Statement {
            sql: &pack_sql,
            params,
            bytes: pack_bytes + nonce.len() as u64,
        });
    }
    let (row_values, row_bytes) = row_values(batch).map_err(|_| BackendError::Integrity)?;
    let allow_existing = true;
    let mut rows: Vec<&(dyn ToSql + Sync)> = row_values.iter().map(|value| &**value).collect();
    rows.extend([&nonce as &(dyn ToSql + Sync), &allow_existing]);
    let r5_guard = R5Guard::for_batch(batch);
    let clear_anc_sql = r5_clear_sql(schema);
    let clear_anc_params = r5_guard.as_ref().map(R5Guard::params);
    // Schema 7 publications are lock-free (UNIQUE(object_id) + ON CONFLICT DO
    // NOTHING; compaction is already excluded by the Store GC key).
    let mut register = vec![
        Request::Simple(&check),
        Request::Statement {
            sql: &row_sql,
            params: &rows,
            bytes: row_bytes + nonce.len() as u64 + 1,
        },
    ];
    if let (Some(guard), Some(params)) = (&r5_guard, &clear_anc_params) {
        register.push(Request::Statement {
            sql: &clear_anc_sql,
            params,
            bytes: guard.bytes(),
        });
    }
    register.push(Request::Simple(&check));
    register.push(Request::Simple("COMMIT"));
    // In the replies of both flights together, the rows' reply follows the
    // upload's and the pre-row check.
    let row_index = upload.len() + 1;
    let expected_replies = upload.len() + register.len();
    let release = barrier_leftover(schema);
    session.decided_turn(|turn| {
        let mut texts = vec![pack_sql.as_str(), row_sql.as_str()];
        if r5_guard.is_some() {
            texts.push(clear_anc_sql.as_str());
        }
        let prepared = turn.prepare_unit(&texts)?;
        let (uploaded, trusted) =
            turn.send_in_unit(&prepared, &upload, true, &release, |replies, trusted| {
                let unknown = !trusted;
                ((replies, trusted), unknown)
            })?;
        if !trusted || uploaded.iter().any(Result::is_err) {
            let verdict = decide(batch, &uploaded, trusted, row_index, expected_replies);
            turn.count_unit(false);
            return Err(verdict.err().unwrap_or(BackendError::Unknown));
        }
        // The turn's end rolls the open transaction back.
        if let Some(after) = after {
            if after.recv() != Ok(true) {
                return Err(BackendError::Cancelled);
            }
        }
        let outcome =
            turn.send_in_unit(&prepared, &register, false, &release, |replies, trusted| {
                let mut all = uploaded;
                all.extend(replies);
                let verdict = decide(batch, &all, trusted, row_index, expected_replies);
                let unknown = verdict == Err(BackendError::Unknown);
                (verdict, unknown)
            })?;
        turn.count_unit(outcome.is_ok());
        outcome
    })
}

fn decide(
    batch: &Publication,
    replies: &[Result<Reply, Refusal>],
    trusted: bool,
    row_index: usize,
    expected_replies: usize,
) -> Result<Published, BackendError> {
    for (index, reply) in replies.iter().enumerate() {
        let Err(refusal) = reply else { continue };
        return Err(match &refusal.code {
            Some(code) if index == 0 && *code == SqlState::DIVISION_BY_ZERO => BackendError::Stale,
            Some(_) => refusal.error,
            None if !refusal.sent && trusted => refusal.error,
            None => BackendError::Unknown,
        });
    }
    if !trusted || replies.len() != expected_replies {
        return Err(BackendError::Unknown);
    }
    // A malformed receipt after COMMIT may have applied the writes. Only a
    // validated reply lets the Save discard its previous custody.
    let Ok(Reply::Rows(rows)) = &replies[row_index] else {
        return Err(BackendError::Unknown);
    };
    let [row] = rows.as_slice() else {
        return Err(BackendError::Unknown);
    };
    let declared: String = row.try_get(0).map_err(|_| BackendError::Unknown)?;
    let ids: Vec<Vec<u8>> = row.try_get(1).map_err(|_| BackendError::Unknown)?;
    if declared.parse::<usize>().ok() != Some(ids.len()) || ids.len() > batch.objects.len() {
        return Err(BackendError::Unknown);
    }
    let mut inserted = BTreeSet::new();
    for id in ids {
        let id = ObjectId::from_bytes(&id).map_err(|_| BackendError::Unknown)?;
        if !inserted.insert(id) {
            return Err(BackendError::Unknown);
        }
    }
    let lost = batch
        .objects
        .iter()
        .filter_map(|object| (!inserted.remove(&object.object_id)).then_some(object.object_id))
        .collect();
    if !inserted.is_empty() {
        return Err(BackendError::Unknown);
    }
    Ok(Published { lost })
}

pub(crate) fn pack_sql(hybrid: bool) -> &'static str {
    if hybrid {
        include_str!("../../../../sql/postgresql/fused/hybrid_pack.sql")
    } else {
        PACK
    }
}
pub(crate) const PACK: &str = include_str!("../../../../sql/postgresql/fused/pack.sql");
pub(crate) const ROWS: &str = include_str!("../../../../sql/postgresql/fused/rows.sql");

/// One value bound in binary.
pub(crate) type Value<'a> = Box<dyn ToSql + Sync + 'a>;

pub(crate) fn bytes(value: &[u8]) -> Value<'static> {
    Box::new(value.to_vec())
}

pub(crate) fn optional(value: Option<&[u8]>) -> Value<'static> {
    Box::new(value.map(<[u8]>::to_vec))
}

/// Pack bytes bound by one pack insert statement. The driver encodes each
/// statement into a buffer and copies it into the connection's write
/// buffer, and both keep their grown capacity for the connection's life.
/// Splitting keeps the pack statements' share of that capacity near one
/// ordinary pack, however many packs the batch holds; they stay in the same
/// message and transaction. A singleton pack, up to `SINGLETON_PACK_LIMIT`,
/// cannot be split and is sent alone. The retained capacity is therefore
/// the largest single statement: a singleton pack, or the rows or hint
/// statement at their limits (`TRANSACTION_ROW_LIMIT` rows, `ARRAY_ROWS`
/// hint blocks).
const STATEMENT_PACK_BYTES: usize = layerfs_storage::policy::PACK_LIMIT;

/// The pack insert parameters of `packs`, one entry per statement: the
/// contiguous runs of at most [`STATEMENT_PACK_BYTES`] body bytes, each
/// holding at least one pack, in order. None for no packs.
pub(crate) fn pack_statements(
    packs: &[PublishedPack],
    hybrid: bool,
) -> Result<Vec<(Vec<Value<'_>>, u64)>, Fused> {
    let mut statements = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (index, pack) in packs.iter().enumerate() {
        let length = pack.body().len();
        if index > start && bytes + length > STATEMENT_PACK_BYTES {
            statements.push(pack_values(&packs[start..index], hybrid)?);
            (start, bytes) = (index, 0);
        }
        bytes += length;
    }
    if start < packs.len() {
        statements.push(pack_values(&packs[start..], hybrid)?);
    }
    Ok(statements)
}

/// The pack rows of `packs`, as `objects::publish::packs` writes them.
fn pack_values(packs: &[PublishedPack], hybrid: bool) -> Result<(Vec<Value<'_>>, u64), Fused> {
    let mut indexes = Vec::new();
    let mut columns = (
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    let mut bound = 0;
    for pack in packs {
        let info = pack.info();
        let body = pack.body();
        let header = layerfs_storage::pack::layout::parse_header(body)
            .map_err(|_| HistoryError::Integrity("pack header"))?;
        let directory = body
            .get(..header.body_offset)
            .ok_or(HistoryError::Integrity("pack directory"))?;
        columns.0.push(info.pack_id);
        columns
            .1
            .push(i64::from(info.domain == PackDomain::Payload));
        columns.2.push(info.key.as_bytes().to_vec());
        columns.3.push(info.length as i64);
        let external = hybrid && info.domain == PackDomain::Payload;
        columns.4.push((!external).then_some(body.as_slice()));
        if hybrid {
            let index = super::super::blob_index::encode(body)
                .map_err(|_| HistoryError::Integrity("pack index"))?;
            bound += index.as_ref().map_or(0, |bytes| bytes.len() as u64);
            indexes.push(index);
        }
        columns.5.push(directory);
        bound += 56 + directory.len() as u64;
        if !external {
            bound += body.len() as u64;
        }
    }
    let mut values: Vec<Value<'_>> = vec![
        Box::new(columns.0),
        Box::new(columns.1),
        Box::new(columns.2),
        Box::new(columns.3),
        Box::new(columns.4),
        Box::new(columns.5),
    ];
    if hybrid {
        values.push(Box::new(indexes));
    }
    Ok((values, bound))
}

/// The 23 columns of `publish_rows`, as `objects::publish::rows` binds them.
pub(crate) fn row_values(batch: &Publication) -> Result<(Vec<Value<'static>>, u64), Fused> {
    let objects = &batch.objects;
    let column = |f: fn(&layerfs_storage::location::ObjectLocation) -> i64| -> Vec<i64> {
        objects.iter().map(f).collect()
    };
    let ids: Vec<Vec<u8>> = objects
        .iter()
        .map(|o| o.object_id.as_bytes().to_vec())
        .collect();
    let metadata: i64 = batch
        .packs
        .iter()
        .filter(|pack| pack.info().domain == PackDomain::Metadata)
        .map(|pack| pack.info().length as i64)
        .sum();
    let stored: i64 = batch.packs.iter().map(|p| p.info().length as i64).sum();
    let values = crate::storage::blocks::values::encode(&batch.inode_values)
        .map_err(|_| HistoryError::Integrity("inode value block"))?;
    let (release, first, count) = match batch.release_ordinals {
        Some((first, count)) => (true, i64::from(first), count as i64),
        None => (false, 0, 0),
    };
    let signatures = &batch.signatures;
    let [base_packs, base_groups, base_records] = super::publish::places(batch);
    let bound = objects.len() as u64 * 136
        + values.iter().map(|b| b.body.len() as u64 + 16).sum::<u64>()
        + signatures.len() as u64 * 80
        + 48;
    let out: Vec<Value<'static>> = vec![
        Box::new(ids),
        Box::new(column(|o| i64::from(o.role.code()))),
        Box::new(column(|o| o.canonical_length as i64)),
        Box::new(column(|o| o.pack_id)),
        Box::new(column(|o| o.group_number as i64)),
        Box::new(column(|o| o.record_number as i64)),
        Box::new(stored),
        Box::new(metadata),
        Box::new(
            values
                .iter()
                .map(|b| i64::from(b.first))
                .collect::<Vec<_>>(),
        ),
        Box::new(values.iter().map(|b| b.body.clone()).collect::<Vec<_>>()),
        Box::new(first),
        Box::new(count),
        Box::new(release),
        Box::new(signatures.iter().map(|r| r.slot as i64).collect::<Vec<_>>()),
        Box::new(
            signatures
                .iter()
                .map(|r| r.stamp as i64)
                .collect::<Vec<_>>(),
        ),
        Box::new(
            signatures
                .iter()
                .map(|r| r.object_id.as_bytes().to_vec())
                .collect::<Vec<_>>(),
        ),
        Box::new(
            signatures
                .iter()
                .map(|r| r.signature.to_vec())
                .collect::<Vec<_>>(),
        ),
        Box::new(values.iter().map(|b| i64::from(b.last)).collect::<Vec<_>>()),
        Box::new(
            objects
                .iter()
                .map(|o| o.base.as_ref().map(|b| b.as_bytes().to_vec()))
                .collect::<Vec<_>>(),
        ),
        Box::new(base_packs),
        Box::new(base_groups),
        Box::new(base_records),
        Box::new(super::publish::depths(batch)),
    ];
    Ok((out, bound))
}

/// Batch-only R5 guard inputs for cross-pack in-batch delta chains.
///
/// Only constructed when a batch contains a delta whose in-batch ancestor lives
/// in a different pack of the same batch. In that case, if the ancestor loses
/// `ON CONFLICT (object_id)` AND no other object in the batch keeps a live
/// locator in the ancestor's pack, the delta's `ancestors` list would name a
/// dead pack and trip compaction's `verify_ancestors`. The pipelined SQL checks
/// only the batch's own `object_id`s (hitting the unique `object_id` index,
/// never scanning by `pack_id`) and clears `ancestors` only on rows this batch
/// inserted.
struct R5Guard {
    pack_ids: Vec<i64>,
    pack_obj_ids: Vec<Vec<u8>>,
    delta_ids: Vec<Vec<u8>>,
    delta_pack_ids: Vec<i64>,
    base_ids: Vec<Vec<u8>>,
    base_pack_ids: Vec<i64>,
}

impl R5Guard {
    fn for_batch(batch: &Publication) -> Option<Self> {
        let in_batch: HashMap<ObjectId, (i64, Option<ObjectId>)> = batch
            .objects
            .iter()
            .map(|o| (o.object_id, (o.pack_id, o.base)))
            .collect();
        let mut delta_ids = Vec::new();
        let mut delta_pack_ids = Vec::new();
        let mut base_ids = Vec::new();
        let mut base_pack_ids = Vec::new();
        let mut watched_packs = BTreeSet::new();

        for obj in &batch.objects {
            let mut cur = obj.base;
            let mut depth = 0_usize;
            while let Some(base_id) = cur {
                if depth >= 64 {
                    break;
                }
                depth += 1;
                let Some(&(base_pack, next_base)) = in_batch.get(&base_id) else {
                    break;
                };
                if base_pack != obj.pack_id {
                    delta_ids.push(obj.object_id.as_bytes().to_vec());
                    delta_pack_ids.push(obj.pack_id);
                    base_ids.push(base_id.as_bytes().to_vec());
                    base_pack_ids.push(base_pack);
                    watched_packs.insert(base_pack);
                }
                cur = next_base;
            }
        }
        if delta_ids.is_empty() {
            return None;
        }
        let mut pack_ids = Vec::new();
        let mut pack_obj_ids = Vec::new();
        for obj in &batch.objects {
            if watched_packs.contains(&obj.pack_id) {
                pack_ids.push(obj.pack_id);
                pack_obj_ids.push(obj.object_id.as_bytes().to_vec());
            }
        }
        Some(Self {
            pack_ids,
            pack_obj_ids,
            delta_ids,
            delta_pack_ids,
            base_ids,
            base_pack_ids,
        })
    }

    fn params(&self) -> Vec<&(dyn ToSql + Sync)> {
        vec![
            &self.pack_ids,
            &self.pack_obj_ids,
            &self.delta_ids,
            &self.delta_pack_ids,
            &self.base_ids,
            &self.base_pack_ids,
        ]
    }

    fn bytes(&self) -> u64 {
        (self.pack_obj_ids.len() as u64) * 40 + (self.delta_ids.len() as u64) * 80
    }
}

/// The text of a flight's [`R5Guard`]. The condition beside each key keeps a
/// plan made for a small table from reading the whole of it once it has grown
/// (`session::prepare`).
pub(crate) fn r5_clear_sql(schema: &str) -> String {
    format!(
        "WITH batch_pack_objs(p, i) AS (\
             SELECT * FROM unnest($1::bigint[], $2::bytea[])\
         ), \
         check_pairs(d, dp, b, bp) AS (\
             SELECT * FROM unnest($3::bytea[], $4::bigint[], $5::bytea[], $6::bigint[])\
         ), \
         to_clear AS (\
             SELECT DISTINCT cp.d, cp.dp \
             FROM check_pairs cp \
             JOIN {schema}.object_location xb ON xb.object_id = cp.b \
               AND (xb.pack_id > 0 OR to_tsvector('') IS NULL) \
             WHERE xb.pack_id <> cp.bp \
               AND NOT EXISTS (\
                   SELECT 1 \
                   FROM batch_pack_objs bpo \
                   JOIN {schema}.object_location xo ON xo.object_id = bpo.i \
                     AND (xo.pack_id > 0 OR to_tsvector('') IS NULL) \
                   WHERE bpo.p = cp.bp AND xo.pack_id = cp.bp\
               )\
         ) \
         UPDATE {schema}.object_location o \
         SET ancestors = NULL \
         FROM to_clear tc \
         WHERE o.object_id = tc.d \
           AND (o.pack_id > 0 OR to_tsvector('') IS NULL) \
           AND o.pack_id = tc.dp \
           AND o.ancestors IS NOT NULL"
    )
}

/// Computes the `object_id`s whose `ancestors` must be cleared on the plain
/// `publish::rows` path, using only the batch itself and the `inserted` set.
pub(crate) fn r5_clear_ids_from_inserted(
    objects: &[layerfs_storage::location::ObjectLocation],
    inserted: &BTreeSet<ObjectId>,
) -> Vec<Vec<u8>> {
    let live_packs: BTreeSet<i64> = objects
        .iter()
        .filter(|o| inserted.contains(&o.object_id))
        .map(|o| o.pack_id)
        .collect();
    let in_batch: HashMap<ObjectId, (i64, Option<ObjectId>)> = objects
        .iter()
        .map(|o| (o.object_id, (o.pack_id, o.base)))
        .collect();
    let mut clear = Vec::new();
    for obj in objects {
        if !inserted.contains(&obj.object_id) || obj.base.is_none() {
            continue;
        }
        let mut cur = obj.base;
        let mut depth = 0_usize;
        while let Some(base_id) = cur {
            if depth >= 64 {
                break;
            }
            depth += 1;
            let Some(&(base_pack, next_base)) = in_batch.get(&base_id) else {
                break;
            };
            if !inserted.contains(&base_id) && !live_packs.contains(&base_pack) {
                clear.push(obj.object_id.as_bytes().to_vec());
                break;
            }
            cur = next_base;
        }
    }
    clear
}
