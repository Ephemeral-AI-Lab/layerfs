//! Statements prepared ahead of their first use (#768): a session prepares
//! the texts an operation will send in one flight when it opens, so the
//! operation itself sends no prepare.
//!
//! The server plans a prepared statement anew at each execution while it
//! judges the plan for the values it is given cheaper than one plan for any
//! values. For a read of a few ids that planning took five times as long as
//! the read. The array reads therefore show the planner no array: they take
//! it from a sub-select ([`hidden`]), so both plans cost the same and the
//! server keeps the one for any values from the sixth execution on. It suits
//! every number of ids, because each reaches its table by one probe of a key
//! (`LATERAL ... OFFSET 0`, or `= ANY` of the hidden array), whatever number
//! the planner assumes.
//!
//! It must suit every size of the Store too: made while a table had a few
//! hundred rows, it would read that table once for each id, and go on so
//! once the table has grown, until the server analyzes it again. So each
//! probe carries a condition beside its key that is true for every row by
//! the table's own check, `(x.pack_id>0 OR to_tsvector('') IS NULL)`: its
//! second half never runs, but the planner adds its price (100 operators)
//! for each row a scan would read. The key is then cheaper from about
//! thirty rows on, and the server analyzes no table by itself before
//! more than fifty rows changed (one never analyzed counts as ten pages).
//!
//! The history's reads of many rows by key carry such a condition too (name
//! hints, a window of main's Layers, the ids of a prefix): the planner sees
//! their values, but may keep the plan for any values all the same. A read of
//! one row by its id carries none: a plan made for a small table reads that
//! table once a call, not once for each id.
use super::connection::Session;
use crate::backend::error::BackendError;
use layerfs_telemetry::timer::waits::Wait;

/// `arrays` (a parameter with its type each) as arguments whose values the
/// planner does not see: see the module documentation.
pub(crate) fn hidden(arrays: &[&str]) -> String {
    let each: Vec<String> = arrays
        .iter()
        .map(|array| format!("(SELECT {array})"))
        .collect();
    each.join(",")
}

/// The text an autocommit read sends for `sql` on a session whose open set
/// a generation: the statement with the Store's generation joined as its
/// trailing column (`Transaction::fenced`). A shipped statement ends in `;`,
/// which the extended protocol accepts as one statement but a parenthesized
/// subquery does not.
pub(crate) fn fenced(sql: &str, schema: &str) -> String {
    let statement = sql.trim_end();
    let statement = statement.strip_suffix(';').unwrap_or(statement).trim_end();
    format!(
        "SELECT q.*,f.__layerfs_incarnation FROM ({statement}) q CROSS JOIN \
         (SELECT catalog_incarnation AS __layerfs_incarnation FROM {schema}.history_meta WHERE id=1) f"
    )
}

impl Session {
    /// Prepares every one of `texts` not yet prepared on this session's
    /// connection, all in one flight (one round trip, none when all are
    /// cached), each counted in `prepares`. A prepare changes nothing on
    /// the server, so a refused one is the caller's definite failure; one
    /// whose reply was lost quarantines the session, as any lost reply does.
    ///
    /// Texts that name tables without the schema are prepared inside one
    /// read transaction sent in the same flight, whose `SET LOCAL
    /// search_path` resolves them as the transactions that run them do. When a
    /// lock on a table they name refuses them for `lock_timeout`, this is `Ok`:
    /// each is prepared at its first use, whose call answers for the lock.
    pub(crate) fn prepare(&self, texts: &[String]) -> Result<(), BackendError> {
        let wait = if self.writable {
            Wait::Writer
        } else {
            Wait::Reader
        };
        let turn = self.admission.enter(wait)?;
        let mut state = self.state.lock().map_err(|_| BackendError::Unknown)?;
        self.ready(&mut state, turn.nested)?;
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let begin = self.settings.bounded_read_begin();
        match state.statements_in(&texts, Some(&begin)) {
            Ok(_) => Ok(()),
            Err(e) if e.backend() == BackendError::Busy => Ok(()),
            Err(e) => {
                let error = e.backend();
                if error == BackendError::Unknown {
                    state.quarantine();
                }
                Err(error)
            }
        }
    }
}
