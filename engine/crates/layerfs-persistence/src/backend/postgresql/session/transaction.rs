//! One-attempt transactions: one `BEGIN` round trip with its settings, the
//! body's statements, then `COMMIT`. A lost reply quarantines the session.
use super::{
    connection::{Session, State},
    rows,
};
use crate::backend::error::{BackendError, OutcomeError};
use crate::backend::seam::{Param, Record};
use layerfs_telemetry::timer::waits::Wait;
use postgres::{types::ToSql, types::Type, Row, SimpleQueryMessage};
use std::{
    cell::{Cell, RefCell},
    sync::atomic::Ordering,
    time::Instant,
};

/// What a transaction may do, and whether it waits for the lane row.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Mode {
    /// One read-only snapshot.
    Read,
    /// A write, serialized behind the lane row unless nested in a held lane.
    Write,
    /// A writable repeatable-read snapshot that never waits for the lane row:
    /// the mark's closure and its `kept_node` write see one fixed snapshot
    /// while publications continue. A second mark is the only row-level
    /// contention, and it reports the engine's serialization failure.
    Snapshot,
    /// A write of new immutable rows only (pack bodies), without the lane.
    Stage,

    /// Reads of immutable rows only, each statement on its own (autocommit):
    /// no `BEGIN`/`COMMIT` round trips. Statements name the schema.
    Immutable,
    /// Exactly one read statement on its own (autocommit). One PostgreSQL
    /// statement sees one snapshot, so it may read mutable rows (a Branch
    /// and the roots it resolves to) coherently without `BEGIN`/`COMMIT`.
    /// A second statement is refused before it is sent.
    Statement,
    /// A write that never waits for the lane row: a mount's GC registration
    /// (#768, whose conflicts the advisory keys taken before it exclude), a
    /// reservation, a plain publication (#389), binding hints and file digests.
    /// `READ COMMITTED` with `synchronous_commit` and `lock_timeout`, fenced in
    /// `BEGIN` like every transaction. Its rows are its own (reserved pack ids,
    /// `gc_intent`), one per id by schema 7's unique `object_id` key, or shared
    /// `file_digest` rows, taken by every statement in `(digest, length)` order.
    Admit,
    /// Exactly one statement on its own (autocommit) that may write, sent as
    /// written: no generation column is joined around it, because its text
    /// carries the check it needs (the GC session keys, an owner's release).
    /// A second statement is refused before it is sent.
    Bare,
}

/// Maximum combined request and raw reply charge for one typed read flight.
pub(crate) const READ_FLIGHT_BYTES: u64 = 32 * 1024 * 1024;

/// One bounded, schema-qualified typed read statement for
/// [`Transaction::typed_flight`].
pub struct TypedQuery<'a> {
    /// Statement SQL text (without generation fence; `typed_flight` wraps it).
    pub sql: &'a str,
    /// Bound binary parameters matching the statement's placeholders.
    pub params: &'a [&'a (dyn ToSql + Sync)],
    /// Bound input byte count for `SqlWork::bound_bytes`.
    pub bytes: u64,
    /// Upper bound from the SQL's result shape, including per-row overhead.
    pub reply_bytes: u64,
}

impl TypedQuery<'_> {
    fn flight_bytes(&self) -> u64 {
        // Array elements can carry four bytes of framing each. The product
        // inputs to flights have elements at least that wide. Reserve fixed
        // per-parameter and statement overhead for arrays and fence wrapping.
        self.reply_bytes
            .saturating_add(self.bytes.saturating_mul(2))
            .saturating_add((self.params.len() as u64).saturating_mul(32))
            .saturating_add(self.sql.len() as u64)
            .saturating_add(1024)
    }
}

pub(crate) struct Transaction<'a> {
    pub(super) state: RefCell<&'a mut State>,
    uncertain: Cell<bool>,
    /// The first statement the server refused with a SQLSTATE: what a
    /// `COMMIT` of the aborted transaction it left reports (#768).
    refused: Cell<Option<BackendError>>,
    diagnostic: bool,
    /// `Mode::Statement`: whether its one statement was already sent.
    single: Option<Cell<bool>>,

    /// The generation an autocommit read must still see (spec 5.2). The read's
    /// one statement joins it as a trailing column, so the check costs no extra
    /// round trip. `None` inside a transaction (its `BEGIN` batch checks) and on
    /// a session whose open has not set a generation yet (the open check).
    pub(super) fence: Option<u64>,
    /// The Store's checked schema, for statements that name it.
    pub(crate) schema: &'a str,
    /// Pack rows held for the scoped reads a caller announced
    /// (`objects::read::expect`).
    pub(crate) packs: RefCell<super::super::objects::read::HeldPacks>,
    /// Inode value blocks this transaction has read
    /// (`metadata::values::inode_values_ahead`).
    pub(crate) values: RefCell<super::super::metadata::values::HeldBlocks>,
    /// Locators this transaction was told to expect lookups of
    /// (`metadata::locations::expect_locations`).
    pub(crate) located: RefCell<super::super::metadata::locations::HeldLocations>,
    /// Replies to statements sent before the body asks for them.
    pub(super) ahead: RefCell<super::ahead::Ahead>,
}

impl Transaction<'_> {
    pub(crate) fn diagnostic_peer(&self) -> Option<super::driver::PeerDial> {
        self.state.borrow().client.diagnostic_peer()
    }

    /// A dedicated reader has no generation fence or session custody. Its
    /// first data snapshot is imported from the parent audit transaction.
    pub(crate) fn imported<T>(
        client: super::driver::Driver,
        schema: &str,
        begin: &str,
        body: impl FnOnce(&Transaction<'_>) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        let mut state = State::diagnostic(client);
        let begin = state
            .client
            .batch_execute(begin)
            .map_err(|error| error.backend());
        let result = begin.and_then(|()| {
            let tx = Transaction {
                diagnostic: true,
                state: RefCell::new(&mut state),
                uncertain: Cell::new(false),
                refused: Cell::new(None),
                single: None,
                fence: None,
                schema,
                packs: RefCell::default(),
                values: RefCell::default(),
                located: RefCell::default(),
                ahead: RefCell::default(),
            };
            body(&tx)
        });
        // The diagnostic driver already attempted and recorded rollback on
        // interruption. Do not start another cancellation grace period.
        let released = match state.client.released() {
            Some(released) => released,
            None => match state.client.batch_execute("ROLLBACK") {
                Ok(()) => true,
                Err(_) => state.client.released() == Some(true),
            },
        };
        if released {
            result
        } else {
            Err(BackendError::Unknown)
        }
    }

    /// Whether statements run as written, with no generation fence wrapped
    /// around them: true inside a transaction.
    pub(crate) fn unfenced(&self) -> bool {
        self.fence.is_none()
    }

    /// Statements this session has sent so far, this transaction's included.
    pub(crate) fn statements(&self) -> u64 {
        self.state.borrow().work.statements
    }

    /// The epoch of the connection this turn runs on (`State::closed`), for
    /// a later turn pinned to it (`Session::ready_pinned`).
    pub(crate) fn epoch(&self) -> u64 {
        self.state.borrow().closed
    }

    /// Online engine check preserving the server's concrete corruption verdict.
    /// Other refusals (including permissions) retain ordinary typed custody.
    pub(crate) fn engine_check(
        &self,
        sql: &str,
        oid: i64,
        corrupt: &mut bool,
    ) -> Result<Vec<Record>, BackendError> {
        self.apart()?;
        let start = Instant::now();
        let mut state = self.state.borrow_mut();
        self.checked(state.client.batch_execute("SAVEPOINT verify_relation"))?;
        let result = state
            .client
            .prepare(sql)
            .and_then(|statement| state.client.query(&statement, &[&oid]));
        state.work.statements += 1;
        state.work.round_trips += 1;
        state.work.bound_bytes += 8;
        state.work.statement_ns += start.elapsed().as_nanos() as u64;
        if let Err(error) = result {
            if let Some(code) = error.code() {
                *corrupt = matches!(code.code(), "XX001" | "XX002");
                self.checked(state.client.batch_execute(
                    "ROLLBACK TO SAVEPOINT verify_relation; RELEASE SAVEPOINT verify_relation",
                ))?;
                return Err(if *corrupt {
                    BackendError::Integrity
                } else {
                    error.backend()
                });
            }
            return self.checked(Err(error));
        }
        self.checked(
            state
                .client
                .batch_execute("RELEASE SAVEPOINT verify_relation"),
        )?;
        self.checked(result)?.iter().map(rows::record).collect()
    }
    pub(super) fn checked<T>(
        &self,
        result: Result<T, super::driver::Error>,
    ) -> Result<T, BackendError> {
        result.map_err(|e| {
            let error = if self.diagnostic && e.code().is_some_and(|c| c.code() == "42501") {
                BackendError::ReadOnly
            } else {
                e.backend()
            };
            if error == BackendError::Unknown {
                self.uncertain.set(true);
            } else if e.code().is_some() && self.refused.get().is_none() {
                self.refused.set(Some(error));
            }
            error
        })
    }

    /// Refuses a second statement in a `Mode::Statement` body.
    fn admit(&self) -> Result<(), BackendError> {
        match &self.single {
            Some(sent) if sent.replace(true) => Err(BackendError::Integrity),
            _ => Ok(()),
        }
    }

    /// Whether this is a transaction of this session, with its `BEGIN`.
    pub(super) fn in_transaction(&self) -> bool {
        self.unfenced() && self.single.is_none() && !self.diagnostic
    }

    /// [`Self::admit`] for a statement that [`Self::query`] does not send:
    /// no reply sent ahead is used after it.
    pub(super) fn apart(&self) -> Result<(), BackendError> {
        self.ahead.borrow_mut().end()?;
        self.admit()
    }

    /// One statement with engine-neutral parameters and owned results.
    pub(crate) fn query(&self, sql: &str, params: Vec<Param>) -> Result<Vec<Record>, BackendError> {
        self.admit()?;
        let start = Instant::now();
        let mut state = self.state.borrow_mut();
        let text = self.fenced(sql);
        let answered = match self.ahead.borrow_mut().next(&text, &params)? {
            None => state.client.answered(&text, &params),
            reply => reply,
        };
        let round_trips = u64::from(answered.is_none());
        let statement = state.statement(&text);
        let statement = self.checked(statement)?;
        if statement.params().len() != params.len() {
            return Err(BackendError::Integrity);
        }
        let mut bound = Vec::with_capacity(params.len());
        let mut bytes = 0;
        for (param, ty) in params.into_iter().zip(statement.params()) {
            let (value, size) = rows::bind(param, ty)?;
            bound.push(value);
            bytes += size;
        }
        let refs: Vec<&(dyn ToSql + Sync)> = bound.iter().map(|b| b.as_ref()).collect();
        let result = answered.unwrap_or_else(|| state.client.query(&statement, &refs));
        let mut returned_bytes = 0u64;
        let result = self.checked(result).and_then(|rows| {
            returned_bytes = rows.iter().map(rows::row_bytes).sum();
            let mut records = rows
                .iter()
                .map(rows::record)
                .collect::<Result<Vec<_>, _>>()?;
            self.check_fence(&mut records)?;
            Ok(records)
        });
        let work = &mut state.work;
        work.statements += 1;
        work.round_trips += round_trips;
        work.bound_bytes += bytes;
        work.statement_ns += start.elapsed().as_nanos() as u64;
        if let Ok(rows) = &result {
            work.returned_rows += rows.len() as u64;
            work.returned_bytes += returned_bytes;
        }
        result
    }

    /// One statement with engine-typed parameters (arrays, borrowed bytes).
    pub(crate) fn typed(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        bytes: u64,
    ) -> Result<Vec<Row>, BackendError> {
        self.apart()?;
        let start = Instant::now();
        let mut state = self.state.borrow_mut();
        let text = self.fenced(sql);
        let statement = state.statement(&text);
        let statement = self.checked(statement)?;
        let result = state.client.query(&statement, params);
        let result = self.checked(result);
        if let Ok(rows) = &result {
            check_typed_fence(rows, self.fence)?;
        }
        let work = &mut state.work;
        work.statements += 1;
        work.round_trips += 1;
        work.bound_bytes += bytes;
        work.statement_ns += start.elapsed().as_nanos() as u64;
        if let Ok(rows) = &result {
            work.returned_rows += rows.len() as u64;
            work.returned_bytes += rows.iter().map(rows::row_bytes).sum::<u64>();
        }
        result
    }

    /// Two bounded typed immutable requests in one flight. Each statement has
    /// its ordinary generation fence. Both replies are inspected for a lost
    /// connection before the caller consumes them in statement order.
    pub(crate) fn typed_pair(
        &self,
        sql: &str,
        params: [&[&(dyn ToSql + Sync)]; 2],
        bytes: [u64; 2],
        reply_bytes: [u64; 2],
    ) -> Result<[Result<Vec<Row>, BackendError>; 2], BackendError> {
        let queries = [
            TypedQuery {
                sql,
                params: params[0],
                bytes: bytes[0],
                reply_bytes: reply_bytes[0],
            },
            TypedQuery {
                sql,
                params: params[1],
                bytes: bytes[1],
                reply_bytes: reply_bytes[1],
            },
        ];
        self.typed_flight(&queries)?
            .try_into()
            .map_err(|_| BackendError::Integrity)
    }

    /// N independent bounded typed read statements sent in one autocommit
    /// flight (layerfs-project#290 R2).
    ///
    /// Every statement carries its own trailing generation column and fence
    /// check (`check_typed_fence`); any uncached statements are prepared
    /// together in one prepare flight before sending. Refused inside
    /// `Mode::Statement`/`Mode::Bare` (`single.is_some()`) and on diagnostic
    /// sessions. Parameter counts are checked before sending anything. One
    /// attempt, zero retries: an unsent statement past an encoding error fails
    /// definitely without quarantining; any sent statement with an unknown
    /// outcome (lost reply / dropped connection) quarantines the session.
    pub(crate) fn typed_flight(
        &self,
        queries: &[TypedQuery<'_>],
    ) -> Result<Vec<Result<Vec<Row>, BackendError>>, BackendError> {
        use super::pipeline::{Bound, Reply};
        if self.single.is_some() || self.diagnostic {
            return Err(BackendError::Integrity);
        }
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        self.ahead.borrow_mut().end()?;
        let flight_bytes = queries
            .iter()
            .map(TypedQuery::flight_bytes)
            .fold(0, u64::saturating_add);
        if flight_bytes > READ_FLIGHT_BYTES {
            return Err(BackendError::Integrity);
        }
        let started = Instant::now();
        let mut state = self.state.borrow_mut();
        let fenced: Vec<std::borrow::Cow<'_, str>> =
            queries.iter().map(|q| self.fenced(q.sql)).collect();
        let sqls: Vec<&str> = fenced.iter().map(std::borrow::Cow::as_ref).collect();
        let prepared = self.checked(state.statements_in(&sqls, None))?;
        for (statement, query) in prepared.iter().zip(queries) {
            if statement.params().len() != query.params.len() {
                return Err(BackendError::Integrity);
            }
        }
        let requests: Vec<Bound<'_>> = prepared
            .iter()
            .zip(queries)
            .map(|(statement, query)| Bound::Prepared(statement, query.params))
            .collect();
        let flight = self.checked(state.client.pipeline(&requests))?;
        let sent = flight.sent;
        let work = &mut state.work;
        work.round_trips += u64::from(sent != 0);
        work.statements += sent as u64;
        work.bound_bytes += queries[..sent].iter().map(|q| q.bytes).sum::<u64>();
        work.statement_ns += started.elapsed().as_nanos() as u64;
        let mut lost = false;
        let mut replies = Vec::with_capacity(queries.len());
        for (index, reply) in flight.replies.into_iter().enumerate() {
            let outcome = if index >= sent {
                match reply {
                    Err(error) => Err(error.unsent().backend()),
                    Ok(_) => Err(BackendError::Integrity),
                }
            } else {
                match reply.map_err(|error| error.backend()) {
                    Ok(Reply::Rows(rows)) => match check_typed_fence(&rows, self.fence) {
                        Ok(()) => {
                            work.returned_rows += rows.len() as u64;
                            work.returned_bytes += rows.iter().map(rows::row_bytes).sum::<u64>();
                            Ok(rows)
                        }
                        Err(err) => Err(err),
                    },
                    Ok(Reply::Messages(_)) => Err(BackendError::Integrity),
                    Err(err) => {
                        if err == BackendError::Unknown {
                            lost = true;
                        }
                        Err(err)
                    }
                }
            };
            replies.push(outcome);
        }
        if lost {
            self.uncertain.set(true);
            state.quarantine();
        }
        Ok(replies)
    }

    /// One `COPY … FROM STDIN (FORMAT binary)`; `rows` writes every row.
    pub(crate) fn copy_in(
        &self,
        sql: &str,
        types: &[Type],
        rows: impl FnOnce(&mut super::driver::CopyRows<'_>) -> Result<(), postgres::Error>,
    ) -> Result<u64, BackendError> {
        self.apart()?;
        let start = Instant::now();
        let mut state = self.state.borrow_mut();
        let result = (|| {
            // The cached prepare (counted once per connection), the start
            // (CopyInResponse) and the finish; the rows stream between them.
            let statement = state.statement(sql)?;
            state.work.round_trips += 2;
            let mut writer = state.client.copy_in(&statement, types)?;
            rows(&mut writer).map_err(super::driver::Error::from)?;
            writer.finish().map_err(super::driver::Error::from)
        })();
        state.work.statements += 1;
        state.work.statement_ns += start.elapsed().as_nanos() as u64;
        drop(state);
        self.checked(result)
    }

    /// A script of statements without parameters (schema creation).
    pub(crate) fn batch(&self, sql: &str) -> Result<(), BackendError> {
        self.apart()?;
        let mut state = self.state.borrow_mut();
        let result = state.client.batch_execute(sql);
        state.work.statements += 1;
        state.work.round_trips += 1;
        drop(state);
        self.checked(result)
    }
}

impl Session {
    pub(crate) fn run<T, E: From<BackendError> + OutcomeError>(
        &self,
        writable: bool,
        body: impl FnOnce(&Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let mode = if writable { Mode::Write } else { Mode::Read };
        self.run_as(mode, body)
    }

    /// [`Self::run`] without the generation fence: the Store diagnostic is an
    /// observation of a Store whose authority may have changed, and reports the
    /// change itself instead of refusing with `Stale` (spec 5.2). It is
    /// read-only on a read-only session exactly like [`Self::run`].
    pub(crate) fn run_observed<T>(
        &self,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
        released: &mut Option<bool>,
        body: impl FnOnce(&Transaction<'_>) -> Result<T, BackendError>,
    ) -> Result<T, layerfs_storage::port::PersistenceError> {
        // Capture the cleanup outcome before admitting another check on this
        // handle. No waiting caller may signal the operation ahead of it.
        let start = Instant::now();
        let wait = if self.writable {
            Wait::Writer
        } else {
            Wait::Reader
        };
        let turn = self.admission.enter(wait)?;
        let mut state = self.state.lock().map_err(|_| BackendError::Unknown)?;
        let target = state.client.cancellation();
        let result = crate::diagnostic::with_cancellation(cancelled, target, || {
            // Keep admission and quarantine precedence. An already stopped
            // caller must not race its relay to the first poll of BEGIN.
            if !state.quarantined && cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(BackendError::Cancelled);
            }
            let unfenced = (Mode::Read, false, None);
            self.turn(&mut state, turn.nested, unfenced, start, body)
        })?;
        *released = state.client.released();
        if !state.client.finish_observation() {
            state.quarantine();
        }
        result.map_err(Into::into)
    }

    /// One writable repeatable-read snapshot without the publication lane.
    /// Used by the mark, whose only writes are `kept_node` rows.
    pub(crate) fn run_snapshot<T, E: From<BackendError> + OutcomeError>(
        &self,
        body: impl FnOnce(&Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.run_as(Mode::Snapshot, body)
    }

    /// Immutable rows (packs, locations, inode values) read without a
    /// transaction, as on SQLite: no row they read ever changes.
    pub(crate) fn read_immutable<T, E: From<BackendError> + OutcomeError>(
        &self,
        body: impl FnOnce(&Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.run_as(Mode::Immutable, body)
    }

    /// One read statement on its own snapshot, with no `BEGIN`/`COMMIT`
    /// round trips; its SQL names the schema.
    ///
    /// On a read-only session that reopens (the Store service's readers), a
    /// statement whose outcome is unknown is read once more, on a new
    /// connection, when this attempt did not open the connection it failed
    /// on (layerfs-project#283). A backend that ended while the reader was
    /// idle (terminated, a restart, an idle timeout) still looks alive to a
    /// call that starts before its end reaches the client, just behind its
    /// last reply: the statement is sent to it and refused. The statement
    /// is the body's only one and a read, so the body saw nothing but the
    /// refusal and nothing changed on the server. The second attempt takes
    /// its turn like any call: it reopens within the session's one reopen
    /// per call ([`super::reopen::one_call`]), and a refused reopen answers
    /// its error.
    pub(crate) fn read_statement<T, E: From<BackendError> + OutcomeError>(
        &self,
        mut body: impl FnMut(&Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let reopened = self.reopened_so_far();
        match self.run_as(Mode::Statement, &mut body) {
            Err(error) if error.uncertain() && self.read_again(reopened) => {
                self.run_as(Mode::Statement, body)
            }
            answer => answer,
        }
    }

    /// The session's reopens so far; `None` when its state is unreadable.
    fn reopened_so_far(&self) -> Option<u64> {
        self.state.lock().ok().map(|state| state.work.reopens)
    }

    /// Whether a read-only, reopening session's read refused with an
    /// unknown outcome is read once more ([`Self::read_statement`]): the
    /// refusal quarantined it, and no reopen happened since `before`, so
    /// the connection it failed on was not one this attempt opened.
    fn read_again(&self, before: Option<u64>) -> bool {
        if self.writable || !self.reopens.load(Ordering::SeqCst) {
            return false;
        }
        let Ok(state) = self.state.lock() else {
            return false;
        };
        state.quarantined && before == Some(state.work.reopens)
    }

    pub(crate) fn run_as<T, E: From<BackendError> + OutcomeError>(
        &self,
        mode: Mode,
        body: impl FnOnce(&Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.run_turn(mode, None, body, |_, _| {})
    }

    /// One fenced turn of `mode`, pinned to the connection of epoch `pin`
    /// when given ([`Session::ready_pinned`]), with `after` run on its
    /// result before the turn ends: a change to what the session holds
    /// (`held_ops`, `orphans`) made there cannot interleave with a reopen.
    pub(crate) fn run_turn<T, E: From<BackendError> + OutcomeError>(
        &self,
        mode: Mode,
        pin: Option<u64>,
        body: impl FnOnce(&Transaction<'_>) -> Result<T, E>,
        after: impl FnOnce(&mut State, &Result<T, E>),
    ) -> Result<T, E> {
        if !matches!(mode, Mode::Read | Mode::Immutable | Mode::Statement) && !self.writable {
            return Err(BackendError::ReadOnly.into());
        }
        let start = Instant::now();
        let wait = if self.writable {
            Wait::Writer
        } else {
            Wait::Reader
        };
        let turn = self.admission.enter(wait).map_err(E::from)?;
        let mut guard = self
            .state
            .lock()
            .map_err(|_| E::from(BackendError::Unknown))?;
        let state: &mut State = &mut guard;
        let result = self.turn(state, turn.nested, (mode, true, pin), start, body);
        after(state, &result);
        result
    }

    fn turn<T, E: From<BackendError> + OutcomeError>(
        &self,
        state: &mut State,
        nested: bool,
        (mode, fenced, pin): (Mode, bool, Option<u64>),
        start: Instant,
        body: impl FnOnce(&Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.ready_pinned(state, nested, pin).map_err(E::from)?;
        // Spec 5.2: the generation check rides in the statements a client
        // already sends. A transaction checks it in the same round trip as its
        // `BEGIN`, so the `AccessShareLock` it takes on `history_meta` holds
        // until `COMMIT`: a swap that starts after this point meets
        // `LOCK TABLE ... ACCESS EXCLUSIVE NOWAIT` and abandons. An autocommit
        // read (`Statement`/`Immutable`) joins the same column into its one
        // statement below. A session whose open has not set a generation (the
        // open's own check) is unfenced.
        let generation = fenced
            .then(|| self.incarnation.load(Ordering::SeqCst))
            .filter(|generation| *generation != 0);
        let transactional = matches!(
            mode,
            Mode::Read | Mode::Write | Mode::Snapshot | Mode::Stage | Mode::Admit
        );
        let expected = generation.filter(|_| transactional);
        let autocommit = generation.filter(|_| matches!(mode, Mode::Immutable | Mode::Statement));
        // A write nested in this thread's held lane relies on the lane
        // connection's row lock: it holds the lane barrier shared and checks
        // that lane transaction in its COMMIT round trip (finding #10).
        let in_lane = nested && mode == Mode::Write;
        // A write outside a held lane takes the lane row and
        // passes the barrier itself; its rollback also releases a barrier a
        // cancelled statement left held (#776 P6).
        // A Stage transaction is the compaction swap's, which takes the lane
        // row and its barrier itself (#776 P5): its rollback releases a
        // barrier a failed statement left held, and matches nothing otherwise.
        let leftover = (!nested && matches!(mode, Mode::Write | Mode::Stage))
            .then(|| super::profile::barrier_leftover(&self.settings.schema))
            .unwrap_or_default();
        let begin = match mode {
            Mode::Read => self.settings.read_begin(),
            Mode::Snapshot => self.settings.snapshot_begin(),
            Mode::Write if in_lane => self.settings.write_begin(false) + &self.settings.in_lane(),
            Mode::Write => self.settings.write_begin(true),
            Mode::Stage => self.settings.write_begin(false),
            // A write without the lane row, under the lane's lock_timeout.
            Mode::Admit => self.settings.publish_begin(),
            Mode::Immutable | Mode::Statement | Mode::Bare => {
                let single = matches!(mode, Mode::Statement | Mode::Bare).then(|| Cell::new(false));
                let result = immutable(state, &self.settings.schema, single, autocommit, body);
                state.work.transaction_ns += start.elapsed().as_nanos() as u64;
                return result;
            }
        };
        let schema = self.settings.schema.as_str();
        let result = (|| {
            state.work.round_trips += 1;
            if let Some(expected) = expected {
                // A REPEATABLE READ snapshot is fixed when the first statement
                // that needs one is analysed, before that statement waits for
                // its `AccessShareLock`: a read queued behind the swap's ACCESS
                // EXCLUSIVE lock would pass the fence at `G` from a snapshot
                // older than the swap's `G + 1`, then resolve the installed
                // tables. `LOCK TABLE` takes no snapshot and is allowed READ
                // ONLY, so the fence read's snapshot follows the swap.
                let lock_first = if matches!(mode, Mode::Read | Mode::Snapshot) {
                    format!("; LOCK TABLE {schema}.history_meta IN ACCESS SHARE MODE")
                } else {
                    String::new()
                };
                let check = format!(
                    "{begin}{lock_first}; SELECT catalog_incarnation::text FROM {schema}.history_meta WHERE id=1"
                );
                match state.client.simple_query(&check) {
                    Ok(messages) => {
                        let mut actual: Option<&str> = None;
                        for message in &messages {
                            if let SimpleQueryMessage::Row(row) = message {
                                actual = row.try_get(0).ok().flatten();
                            }
                        }
                        // An unreadable fence still ends the transaction its
                        // `BEGIN` opened: a `Write` holds the lane row from
                        // there, and leaving it open on a live connection kept
                        // every other writer waiting (#776 P7).
                        let Some(generation) = actual.and_then(|text| text.parse::<u64>().ok())
                        else {
                            if rollback(state, &leftover).is_err() {
                                state.quarantine();
                                return Err(BackendError::Unknown.into());
                            }
                            state.work.rollbacks += 1;
                            return Err(BackendError::Integrity.into());
                        };
                        if generation != expected {
                            if rollback(state, &leftover).is_err() {
                                state.quarantine();
                                return Err(BackendError::Unknown.into());
                            }
                            state.work.rollbacks += 1;
                            return Err(BackendError::Stale.into());
                        }
                    }
                    Err(e) => {
                        let error = e.backend();
                        if error == BackendError::Unknown || rollback(state, &leftover).is_err() {
                            state.quarantine();
                            return Err(BackendError::Unknown.into());
                        }
                        state.work.rollbacks += 1;
                        return Err(error.into());
                    }
                }
            } else if let Err(e) = state.client.batch_execute(&begin) {
                let error = e.backend();
                if error == BackendError::Unknown || rollback(state, &leftover).is_err() {
                    state.quarantine();
                    return Err(BackendError::Unknown.into());
                }
                state.work.rollbacks += 1;
                return Err(error.into());
            }
            state.work.transactions += 1;
            if mode != Mode::Read {
                state.work.write_transactions += 1;
            }
            let (result, uncertain, refused) = {
                let tx = Transaction {
                    diagnostic: matches!(state.client, super::driver::Driver::Diagnostic(_)),
                    state: RefCell::new(&mut *state),
                    uncertain: Cell::new(false),
                    refused: Cell::new(None),
                    single: None,
                    fence: None,
                    schema,
                    packs: RefCell::default(),
                    values: RefCell::default(),
                    located: RefCell::default(),
                    ahead: RefCell::default(),
                };
                let result = body(&tx)
                    .and_then(|value| tx.ahead.borrow_mut().end().map(|()| value).map_err(E::from));
                let uncertain = tx.uncertain.get()
                    || result.as_ref().err().is_some_and(OutcomeError::uncertain);
                (result, uncertain, tx.refused.get())
            };
            if uncertain {
                state.quarantine();
                return Err(BackendError::Unknown.into());
            }
            // A nested write's lane check rides in its COMMIT round trip.
            // Either way a statement runs before the `COMMIT` in the same
            // text: in a transaction the server aborted (a refused statement
            // the body did not propagate) it fails `25P02` and the `COMMIT`
            // is skipped. A `COMMIT` of an aborted transaction rolls it back
            // and answers like success (its tag, `ROLLBACK`, is not read),
            // so it is never sent as one (#768).
            let commit_sql = match in_lane && result.is_ok() {
                true => self.lane_commit().ok(),
                false => Some(GUARDED_COMMIT.to_owned()),
            };
            match result {
                Ok(_) if commit_sql.is_none() => {
                    // No lane transaction is recorded: nothing is kept.
                    lost_lane(state, &leftover)
                }
                Ok(value) => {
                    let commit = Instant::now();
                    state.work.round_trips += 1;
                    let outcome = state
                        .client
                        .batch_execute(commit_sql.as_deref().unwrap_or("COMMIT"));
                    state.work.commit_ns += commit.elapsed().as_nanos() as u64;
                    match outcome {
                        Ok(()) => {
                            state.work.commits += 1;
                            if mode != Mode::Read {
                                state.work.write_commits += 1;
                            }
                            Ok(value)
                        }
                        Err(e) if aborted(&e) => {
                            // The transaction was already aborted: nothing
                            // was committed. It reports the statement the
                            // server refused first.
                            if rollback(state, &leftover).is_err() {
                                state.quarantine();
                                return Err(BackendError::Unknown.into());
                            }
                            state.work.rollbacks += 1;
                            Err(refused.unwrap_or(BackendError::Integrity).into())
                        }
                        Err(e) if in_lane && lane_lost(&e) => {
                            // The check failed and the server skipped the
                            // COMMIT: the lane was lost, nothing is kept.
                            self.close_lane();
                            lost_lane(state, &leftover)
                        }
                        Err(e) => {
                            // A COMMIT whose reply was lost is uncertain; one
                            // the server refused (a deferred constraint) rolled
                            // back. The statement before it in the same text
                            // (the guard `SELECT`, or a nested write's lane
                            // check) may have failed with another definite
                            // error (a `statement_timeout`, a cancel): the
                            // server then skipped the COMMIT and left the
                            // transaction aborted, so it is rolled back
                            // (after a refused COMMIT the ROLLBACK finds no
                            // transaction and only warns).
                            let error = e.backend();
                            if error == BackendError::Unknown || rollback(state, &leftover).is_err()
                            {
                                state.quarantine();
                                return Err(BackendError::Unknown.into());
                            }
                            state.work.rollbacks += 1;
                            Err(error.into())
                        }
                    }
                }
                Err(e) => {
                    if rollback(state, &leftover).is_err() {
                        state.quarantine();
                        return Err(BackendError::Unknown.into());
                    }
                    state.work.rollbacks += 1;
                    Err(e)
                }
            }
        })();
        state.work.transaction_ns += start.elapsed().as_nanos() as u64;
        result
    }
}

impl Transaction<'_> {
    /// The one statement with the generation it must still see joined as its
    /// trailing column (spec 5.2). Autocommit reads name the schema, so the
    /// fence's `history_meta` read is schema-qualified too. A statement that
    /// reads no rows returns no rows: the swap retains exactly the live set
    /// (`live_heads_digest` is unchanged), so an absence at `G` is an absence
    /// at `G + 1` and needs no generation to be answered.
    pub(super) fn fenced<'a>(&self, sql: &'a str) -> std::borrow::Cow<'a, str> {
        match self.fence {
            None => std::borrow::Cow::Borrowed(sql),
            Some(_) => std::borrow::Cow::Owned(super::prepare::fenced(sql, self.schema)),
        }
    }

    /// Checks and removes the joined generation column of a fenced read.
    fn check_fence(&self, rows: &mut [Record]) -> Result<(), BackendError> {
        let Some(expected) = self.fence else {
            return Ok(());
        };
        for row in rows.iter_mut() {
            let actual = match row.cells.pop() {
                Some(crate::backend::seam::Value::Integer(generation)) if generation > 0 => {
                    generation as u64
                }
                _ => return Err(BackendError::Integrity),
            };
            if actual != expected {
                return Err(BackendError::Stale);
            }
        }
        Ok(())
    }
}

/// The same check for a fenced `typed` read, whose raw rows keep the trailing
/// column (its callers read the leading ones by index).
pub(super) fn check_typed_fence(rows: &[Row], fence: Option<u64>) -> Result<(), BackendError> {
    let Some(expected) = fence else {
        return Ok(());
    };
    for row in rows {
        let actual: i64 = row
            .try_get(row.len() - 1)
            .map_err(|_| BackendError::Integrity)?;
        if actual <= 0 {
            return Err(BackendError::Integrity);
        }
        if actual as u64 != expected {
            return Err(BackendError::Stale);
        }
    }
    Ok(())
}

/// A body of autocommit statements; a lost reply still quarantines.
pub(super) fn immutable<T, E: From<BackendError> + OutcomeError>(
    state: &mut State,
    schema: &str,
    single: Option<Cell<bool>>,
    fence: Option<u64>,
    body: impl FnOnce(&Transaction<'_>) -> Result<T, E>,
) -> Result<T, E> {
    let (result, uncertain) = {
        let tx = Transaction {
            diagnostic: matches!(state.client, super::driver::Driver::Diagnostic(_)),
            state: RefCell::new(&mut *state),
            uncertain: Cell::new(false),
            refused: Cell::new(None),
            single,
            fence,
            schema,
            packs: RefCell::default(),
            values: RefCell::default(),
            located: RefCell::default(),
            ahead: RefCell::default(),
        };
        let result = body(&tx);
        let uncertain = tx.uncertain.get();
        (result, uncertain)
    };
    if uncertain || result.as_ref().err().is_some_and(OutcomeError::uncertain) {
        state.quarantine();
        return Err(BackendError::Unknown.into());
    }
    result
}

/// A transaction's `COMMIT`, after a statement that fails `25P02` when the
/// transaction is aborted, so the `COMMIT` of an aborted transaction is
/// never sent ([`aborted`]).
const GUARDED_COMMIT: &str = "SELECT 1; COMMIT";

/// Whether a `COMMIT` batch found its transaction already aborted.
fn aborted(error: &super::driver::Error) -> bool {
    error
        .code()
        .is_some_and(|code| *code == postgres::error::SqlState::IN_FAILED_SQL_TRANSACTION)
}

/// Whether a nested write's COMMIT batch failed its lane check: division by
/// zero (the lane transaction is not in progress) or an id the server does
/// not know (a different server).
fn lane_lost(error: &super::driver::Error) -> bool {
    error.code().is_some_and(|code| {
        *code == postgres::error::SqlState::DIVISION_BY_ZERO
            || *code == postgres::error::SqlState::INVALID_PARAMETER_VALUE
    })
}

/// Rolls back a nested write whose lane was lost: a definite `Closed`.
fn lost_lane<T, E: From<BackendError>>(state: &mut State, leftover: &str) -> Result<T, E> {
    if rollback(state, leftover).is_err() {
        state.quarantine();
        return Err(BackendError::Unknown.into());
    }
    state.work.rollbacks += 1;
    Err(BackendError::Closed.into())
}

fn rollback(state: &mut State, leftover: &str) -> Result<(), super::driver::Error> {
    // The diagnostic driver may already have drained ROLLBACK during
    // cancellation. Never send it twice or quarantine a confirmed release.
    if state.client.released() == Some(true) {
        return Ok(());
    }
    state.work.round_trips += 1;
    let result = state.client.batch_execute(&format!("ROLLBACK{leftover}"));
    if result.is_err() && state.client.released() == Some(true) {
        return Ok(());
    }
    result
}
