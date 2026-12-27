//! One statement's rows taken as its reply arrives, so that what is kept of
//! them is held once, not in the connection's buffers as well.
use super::{
    rows,
    transaction::{check_typed_fence, Transaction},
};
use crate::backend::error::BackendError;
use postgres::{types::ToSql, Row};
use std::time::Instant;

impl Transaction<'_> {
    /// [`Self::typed`], whose rows `each` takes one at a time as the server
    /// sends them, each checked against the generation first. `each` runs
    /// inside this connection's turn and must not use the connection. A
    /// failure it returns is the read's answer, once the rest of the reply
    /// was read and dropped.
    pub(crate) fn typed_each<E: From<BackendError>>(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        bytes: u64,
        mut each: impl FnMut(&Row) -> Result<(), E>,
    ) -> Result<(), E> {
        self.apart()?;
        let start = Instant::now();
        let mut state = self.state.borrow_mut();
        let text = self.fenced(sql);
        let statement = state.statement(&text);
        let statement = self.checked(statement)?;
        let (mut returned_rows, mut returned_bytes) = (0, 0);
        let mut refused = None;
        let result = state.client.query_each(&statement, params, |row| {
            returned_rows += 1;
            returned_bytes += rows::row_bytes(&row);
            let taken = check_typed_fence(std::slice::from_ref(&row), self.fence)
                .map_err(E::from)
                .and_then(|()| each(&row));
            refused = taken.err();
            refused.is_none()
        });
        let result = self.checked(result);
        let work = &mut state.work;
        work.statements += 1;
        work.round_trips += 1;
        work.bound_bytes += bytes;
        work.statement_ns += start.elapsed().as_nanos() as u64;
        work.returned_rows += returned_rows;
        work.returned_bytes += returned_bytes;
        match refused {
            Some(error) => Err(error),
            None => result.map_err(E::from),
        }
    }
}
