//! One inode reservation as one message (#818 W4, `session::alone`): `BEGIN`
//! with the lane row, the reservation (`allocation_reserve`: an upsert whose
//! checks run on the server) and `COMMIT`, in one round trip once its
//! statement is prepared (a writer prepares it ahead, `mount::change_texts`).
//! The answers and their order are `allocation::reserve_inodes`'s: the
//! scope's authority, then the capacity. A refusal writes nothing and commits
//! the empty transaction.
use crate::backend::{
    error::BackendError,
    postgresql::session::{alone, connection::Session},
};
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_history::identity::CatalogId;
use layerfs_history::records::{Reservation, ReserveRequest};
use postgres::Row;

const RESERVE: &str =
    include_str!("../../../../sql/postgresql/history/node/allocation_reserve.sql");

/// The reservation's statement for the Store's `schema`.
pub(crate) fn text(schema: &str) -> String {
    RESERVE.replace("{s}", schema)
}

/// What the reservation's row says.
enum Answer {
    /// The range was taken: the high-water before it.
    Reserved(u64),
    /// Nothing was written: the scope's row as it stands.
    Current(u64, Vec<u8>),
    /// Nothing was written and the scope has no row.
    Absent,
}

/// Reserves `request.count` (at least 1) serials of `request.scope` for
/// `catalog` in one message.
pub(crate) fn run(
    session: &Session,
    catalog: CatalogId,
    request: &ReserveRequest,
) -> HistoryResult<Reservation> {
    let begin = session.settings.write_begin(true);
    let sql = text(&session.settings.schema);
    let scope = request.scope.as_bytes().as_slice();
    let authority = catalog.as_slice();
    // A count past the column's range fits no range: bound as its largest.
    let count = i64::try_from(request.count).unwrap_or(i64::MAX);
    let rows = alone::run(session, &begin, &sql, &[&scope, &authority, &count], 72)?;
    let refused = |what| Err(HistoryError::Integrity(what));
    let capacity = Err(HistoryError::Capacity("inode serials"));
    match answer(&rows)? {
        Answer::Reserved(highwater) => Ok(Reservation {
            scope: request.scope,
            start: highwater + 1,
            count: request.count,
        }),
        Answer::Current(_, owner) if owner.as_slice() != authority => refused("scope authority"),
        Answer::Current(highwater, _) => match highwater.checked_add(request.count) {
            Some(end) if end < i64::MAX as u64 => refused("scope high-water"),
            _ => capacity,
        },
        Answer::Absent if request.count >= i64::MAX as u64 => capacity,
        Answer::Absent => refused("scope high-water"),
    }
}

fn answer(rows: &[Row]) -> Result<Answer, BackendError> {
    let unsigned = |value: i64| u64::try_from(value).map_err(|_| BackendError::Integrity);
    match rows {
        [] => Ok(Answer::Absent),
        [row] => {
            let cell = |at| {
                row.try_get::<_, Option<i64>>(at)
                    .map_err(|_| BackendError::Integrity)
            };
            let owner: Option<Vec<u8>> = row.try_get(2).map_err(|_| BackendError::Integrity)?;
            match (cell(0)?, cell(1)?, owner) {
                (Some(reserved), None, None) => Ok(Answer::Reserved(unsigned(reserved)?)),
                (None, Some(highwater), Some(owner)) => {
                    Ok(Answer::Current(unsigned(highwater)?, owner))
                }
                _ => Err(BackendError::Integrity),
            }
        }
        _ => Err(BackendError::Integrity),
    }
}
