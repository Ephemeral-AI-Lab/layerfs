//! The allocation cursor; a publication's rows are written by `objects::publish`.
use super::super::session::{alone, connection::Session, transaction::Transaction};
use crate::backend::error::BackendError;
use crate::backend::seam::Param;
use postgres::{types::ToSql, Row};

pub(crate) fn cursor(tx: &Transaction<'_>) -> Result<(i64, i64), BackendError> {
    let rows = tx.query(
        "SELECT next_pack_id,next_ordinal FROM store_policy WHERE id=1",
        vec![],
    )?;
    let r = rows.first().ok_or(BackendError::Integrity)?;
    Ok((r.get(0)?, r.get(1)?))
}

pub(crate) fn advance(tx: &Transaction<'_>, pack: i64, ordinal: i64) -> Result<(), BackendError> {
    tx.query(
        "UPDATE store_policy SET next_pack_id=$1,next_ordinal=$2 WHERE id=1",
        vec![Param::I64(pack), Param::I64(ordinal)],
    )?;
    Ok(())
}

/// The block allocation's statement ([`allocate`]); `also` is one more
/// condition.
fn allocate_sql(schema: &str, also: &str) -> String {
    format!(
        "UPDATE {schema}.store_policy SET next_pack_id=next_pack_id+$1,next_ordinal=next_ordinal+$2 \
         WHERE id=1 AND next_pack_id<=9223372036854775807-$1::bigint \
         AND next_ordinal<=$3::bigint-$2::bigint{also} RETURNING next_pack_id-$1,next_ordinal-$2"
    )
}

/// The statement of [`allocate_alone`], which a writer prepares ahead
/// (`mount::change_texts`).
pub(crate) fn alone_sql(schema: &str) -> String {
    allocate_sql(schema, &format!(" AND {}", alone::token(4)))
}

/// [`allocate`] in a transaction of its own that is one message: every Save
/// of the Store takes its ids from this one row, which is then locked for the
/// server's work alone and not for two round trips.
pub(crate) fn allocate_alone(
    session: &Session,
    packs: i64,
    ordinals: i64,
) -> Result<(i64, i64), BackendError> {
    let begin = session.settings.publish_begin();
    let bounds: [&(dyn ToSql + Sync); 3] = [&packs, &ordinals, &crate::backend::ORDINAL_END];
    let rows = alone::run(
        session,
        &begin,
        &alone_sql(&session.settings.schema),
        &bounds,
        24,
    )?;
    let cell = |row: &Row, at| row.try_get(at).map_err(|_| BackendError::Integrity);
    match rows.as_slice() {
        [row] => Ok((cell(row, 0)?, cell(row, 1)?)),
        [] => {
            session.run::<_, BackendError>(false, cursor)?;
            Err(BackendError::Capacity)
        }
        _ => Err(BackendError::Integrity),
    }
}

/// Gives `count` ordinals from `first` on back to the Store, if none was
/// taken after them, in one message: the release a publication carries
/// (`objects::publish`), sent when there is nothing to publish.
pub(crate) fn give_back(session: &Session, first: i64, count: i64) -> Result<(), BackendError> {
    let begin = session.settings.publish_begin();
    let sql = give_back_sql(&session.settings.schema);
    alone::run(session, &begin, &sql, &[&first, &count], 16).map(drop)
}

/// The statement of [`give_back`], prepared ahead with [`alone_sql`].
pub(crate) fn give_back_sql(schema: &str) -> String {
    let token = alone::token(3);
    format!(
        "UPDATE {schema}.store_policy SET next_ordinal=$1::bigint \
         WHERE id=1 AND next_ordinal=$1::bigint+$2::bigint AND {token}"
    )
}

/// Takes both blocks in one `UPDATE … RETURNING`; the bounds are checked in
/// the statement, so a refused block leaves the cursor unchanged. No row
/// means a bound was reached, or the policy row is gone (read to tell them
/// apart, as the two-statement form does).
pub(crate) fn allocate(
    tx: &Transaction<'_>,
    packs: i64,
    ordinals: i64,
) -> Result<(i64, i64), BackendError> {
    let rows = tx.query(
        &allocate_sql(tx.schema, ""),
        vec![
            Param::I64(packs),
            Param::I64(ordinals),
            Param::I64(crate::backend::ORDINAL_END),
        ],
    )?;
    match rows.as_slice() {
        [row] => Ok((row.get(0)?, row.get(1)?)),
        [] => {
            cursor(tx)?;
            Err(BackendError::Capacity)
        }
        _ => Err(BackendError::Integrity),
    }
}
