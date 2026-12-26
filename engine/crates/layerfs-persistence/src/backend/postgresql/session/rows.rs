//! Row conversion, parameter binding and structured PostgreSQL error
//! classification: rows and parameters in and out.
use crate::backend::error::BackendError;
use crate::backend::seam::{Param, Record, Value};
use postgres::{
    types::{FromSql, ToSql, Type},
    Row, SimpleQueryRow,
};

struct WireBytes(u64);

impl<'a> FromSql<'a> for WireBytes {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(raw.len() as u64))
    }

    fn from_sql_null(_ty: &Type) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(0))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

/// Wire column payload bytes returned by one extended-protocol row.
pub(crate) fn row_bytes(row: &Row) -> u64 {
    (0..row.len())
        .map(|index| row.try_get::<_, WireBytes>(index).map_or(0, |b| b.0))
        .sum()
}

/// Text column payload bytes returned by one simple-protocol row.
pub(crate) fn simple_row_bytes(row: &SimpleQueryRow) -> u64 {
    (0..row.len())
        .filter_map(|index| row.get(index))
        .map(|text| text.len() as u64)
        .sum()
}

/// Classifies one failed call. A server error carries its SQLSTATE and is a
/// definite outcome; a closed connection or failed I/O may have lost a
/// reply and is `Unknown`, never guessed either way.
pub(crate) fn error(e: &postgres::Error) -> BackendError {
    if let Some(code) = e.code() {
        return sqlstate(code.code());
    }
    if e.is_closed() {
        return BackendError::Unknown;
    }
    match std::error::Error::source(e) {
        // A value that failed to convert never reached the server.
        Some(source) if !source.is::<std::io::Error>() => BackendError::Integrity,
        _ => BackendError::Unknown,
    }
}

/// Classifies one SQLSTATE. Only the codes that definitively mean the Store
/// ran out of a resource are `Capacity`; a class prefix is not enough, because
/// class 53 also carries the transient connection shortage and class 54 also
/// carries statement-complexity refusals. A code without a rule is `Unknown`,
/// never a guessed verdict.
pub fn sqlstate(code: &str) -> BackendError {
    match code {
        // lock_not_available (lock_timeout), deadlock, serialization failure.
        "55P03" | "40P01" | "40001" => BackendError::Busy,
        // too_many_connections: transient, and this caller already holds a
        // session, so it is retryable rather than a capacity verdict.
        "53300" => BackendError::Busy,
        "25006" => BackendError::ReadOnly,
        "57014" => BackendError::Cancelled,
        // Insufficient resources, definite: disk full, out of memory, a
        // configuration limit, and the class-generic program limit.
        "53100" | "53200" | "53400" | "54000" => BackendError::Capacity,
        // 54001/54011/54023 (statement too complex, too many columns or
        // arguments) are statement refusals, not a capacity refusal. They keep
        // the class-54 verdict of a definite failure, so the caller never
        // treats them as retryable or as an unknown outcome.
        _ if code.starts_with("54") => BackendError::Integrity,
        // invalid_argument_for_power_function: the square root of a negative
        // count, with which the row statements refuse a publication (#1439).
        "2201F" => BackendError::DeepChain,
        // invalid_argument_for_logarithm: the row statements take that of a
        // negative number where a record's base is not where the Save read it.
        "2201E" => BackendError::BaseElsewhere,
        // invalid_argument_for_width_bucket_function: the row statements take
        // a bucket count below one where a record's base is not stored at all.
        "2201G" => BackendError::LostBase,
        _ if code.starts_with("23") || code.starts_with("22") || code.starts_with("42") => {
            BackendError::Integrity
        }
        // A statement the server refused with a reply: cardinality violation
        // (class 21) and PL/pgSQL errors (class P0), among them `P0001` from
        // the `pack_immutable` trigger's RAISE EXCEPTION. The statement, and
        // the transaction it ran in, definitely failed; nothing was committed.
        _ if code.starts_with("21") || code.starts_with("P0") => BackendError::Integrity,
        // Connection, shutdown, resource-class and internal failures: the
        // outcome is unknown.
        _ => BackendError::Unknown,
    }
}

/// One result row as owned engine-neutral values.
pub(crate) fn record(row: &Row) -> Result<Record, BackendError> {
    record_first(row, row.len())
}

/// The first `count` columns of one row, so a large trailing column (a pack
/// body) is not copied with them.
pub(crate) fn record_first(row: &Row, count: usize) -> Result<Record, BackendError> {
    let mut cells = Vec::with_capacity(count.min(row.len()));
    for (index, column) in row.columns().iter().enumerate().take(count) {
        let failed = |e: postgres::Error| error(&e);
        let ty = column.type_();
        let value = if *ty == Type::INT8 {
            row.try_get::<_, Option<i64>>(index)
                .map_err(failed)?
                .map(Value::Integer)
        } else if *ty == Type::INT4 {
            row.try_get::<_, Option<i32>>(index)
                .map_err(failed)?
                .map(|v| Value::Integer(v.into()))
        } else if *ty == Type::INT2 {
            row.try_get::<_, Option<i16>>(index)
                .map_err(failed)?
                .map(|v| Value::Integer(v.into()))
        } else if *ty == Type::BOOL {
            row.try_get::<_, Option<bool>>(index)
                .map_err(failed)?
                .map(|v| Value::Integer(v.into()))
        } else if *ty == Type::BYTEA {
            row.try_get::<_, Option<Vec<u8>>>(index)
                .map_err(failed)?
                .map(Value::Bytes)
        } else if [Type::TEXT, Type::VARCHAR, Type::NAME].contains(ty) {
            row.try_get::<_, Option<String>>(index)
                .map_err(failed)?
                .map(Value::Text)
        } else {
            return Err(BackendError::Integrity);
        };
        cells.push(value.unwrap_or(Value::Null));
    }
    Ok(Record { cells })
}

// Engine-neutral parameters bound to a prepared statement's declared types.

pub(crate) type Bound = Box<dyn ToSql + Sync>;

/// Binds one parameter to the type the server inferred for it. Integers
/// narrow only when they fit; any other mismatch is refused before sending.
pub(crate) fn bind(param: Param, ty: &Type) -> Result<(Bound, u64), BackendError> {
    let narrow = |v: i64| -> Result<Bound, BackendError> {
        Ok(if *ty == Type::INT8 {
            Box::new(v)
        } else if *ty == Type::INT4 {
            Box::new(i32::try_from(v).map_err(|_| BackendError::Integrity)?)
        } else if *ty == Type::INT2 {
            Box::new(i16::try_from(v).map_err(|_| BackendError::Integrity)?)
        } else {
            return Err(BackendError::Integrity);
        })
    };
    Ok(match param {
        Param::I64(v) => (narrow(v)?, 8),
        Param::Text(v) => (v.len() as u64, v).into_bound(),
        Param::Bytes(v) => (v.len() as u64, v).into_bound(),
        Param::OptionalBytes(v) => (v.as_ref().map_or(0, Vec::len) as u64, v).into_bound(),
        Param::OptionalText(v) => (v.as_ref().map_or(0, String::len) as u64, v).into_bound(),
    })
}

/// The type a parameter is sent with in a statement run without a prepare,
/// for which the server named none.
pub(super) fn type_of(param: &Param) -> Type {
    match param {
        Param::I64(_) => Type::INT8,
        Param::Text(_) | Param::OptionalText(_) => Type::TEXT,
        Param::Bytes(_) | Param::OptionalBytes(_) => Type::BYTEA,
    }
}

trait IntoBound {
    fn into_bound(self) -> (Bound, u64);
}
impl<T: ToSql + Sync + 'static> IntoBound for (u64, T) {
    fn into_bound(self) -> (Bound, u64) {
        (Box::new(self.1), self.0)
    }
}
