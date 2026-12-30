//! A fused Workspace Commit on PostgreSQL (#768 stage 2): one transaction
//! sent as one pipelined message, one round trip (one more when a statement
//! is not yet prepared on the connection).
//!
//! The requests, in order:
//!
//! 1. `BEGIN READ COMMITTED`; `SET LOCAL` search_path, synchronous_commit,
//!    lock_timeout and jit; `set_config('layerfs.attempt', nonce, true)` and the
//!    generation fence `1/(catalog_incarnation = G)` (simple text).
//! 2. The pack bodies: `INSERT ... FROM unnest`, binary (only with packs),
//!    one statement per run of at most one ordinary pack's bytes
//!    ([`pack_statements`]), before any lock.
//! 3. The binding hint blocks via `binding_hint_seq` (only with hints),
//!    before any lock: they do not depend on the head.
//! 4. The attempt check, `pg_advisory_xact_lock_shared(store_lane_key)` and
//!    the per-Branch `pg_advisory_xact_lock(branch_key)` (simple text): only
//!    Commits to the same Branch wait for each other. The lock order is
//!    Store key, Branch key, then the `store_totals` shard (step 6), so an
//!    exclusive Store-lane holder never deadlocks with a Commit.
//! 5. The Branch at the expected head and base (the `branch_snapshot`
//!    filters), its root as expected, and `project_epoch.epoch` kept in
//!    `set_config('layerfs.epoch', .., true)`: one statement, one snapshot.
//!    Checked before the rows, so a Commit whose head moved leaves without
//!    publishing under the Branch key. For a Workspace that registered a
//!    mount label, the same statement reads that label by its operation id
//!    (`head_held.sql`, `$7`): the head and the epoch come first, then the
//!    label.
//! 6. The publication's rows (`publish_rows`, checked; only with rows),
//!    updating a PID-sharded `store_totals` row (`id = 1 + abs(pg_backend_pid()) % 64`).
//! 7. The next serial (`history_serial_seq`) and the Commit insert with its
//!    attempt and author, one statement.
//! 8. The Commit's lineage, the parent's line read in SQL (with `ON CONFLICT`
//!    fallback to a new run on sibling-Branch races).
//! 9. The Branch advance, exactly one row.
//! 10. `project_epoch FOR SHARE`, equal to the kept epoch.
//! 11. `COMMIT` (simple text).
//!
//! Every statement checks the attempt token, a transaction-local setting
//! only this transaction has: if `BEGIN` failed and a statement ran on its
//! own, the check fails and the statement (the only one in its implicit
//! transaction) writes nothing. Each request ends in its own `Sync`, so a
//! refused statement leaves the rest answering `25P02` and the `COMMIT`
//! rolls the transaction back; the first refusal decides:
//!
//! | Request | Refusal | Outcome |
//! | --- | --- | --- |
//! | 1 | `22012` (generation moved) | `StaleStore` |
//! | 4, 6 | `55P03`, `40P01` (lock wait) | `Busy` |
//! | 5 | `22012` (Branch moved, absent or retired; root differs) | race |
//! | 5 | `22003` (no `project_epoch` row) | `Conflict("project epoch")` |
//! | 5 | `22P02` (the Workspace's mount label is gone; a held Commit) | `Conflict("holder label is gone")`, no fallback |
//! | 6 | `22012` (an object already stored: a lost identity) | race |
//! | 6 | `22003` (a value block or signature refused) | `Integrity` |
//! | 7 | `22012` (the Commit identity exists) | race |
//! | 8, 9 | `22012` (no parent line; the Branch moved) | race |
//! | 10 | `22012` (the epoch moved or its row went) | `Conflict("project epoch")` |
//! | any | another SQLSTATE with a definite rule (`rows::sqlstate`) | that refusal |
//! | any | a SQLSTATE without one, `25P02` first, or no reply | `UnknownOutcome`, quarantined |
//!
//! A race refusal wrote nothing and is answered [`Fused::Race`]: the caller
//! continues on the separate path, once, and never sends this message again.
//! An unknown outcome is never followed by that path, and neither is a race
//! refusal whose later replies were lost: that session is quarantined, so
//! the race is answered `Conflict` (definite, nothing written) instead. The
//! outcome is decided, and an unknown one quarantines the session, while
//! the session's lock is still held (`Session::pipeline_judged`).
//!
//! The message takes no barrier key (#389). On the failure path only, before
//! the verdict and any fallback, the session still runs the leftover release
//! (`barrier_leftover`, one more round trip), which finds nothing to release
//! after a fused message. An accepted message runs no such scan.
use crate::backend::error::BackendError;
use crate::backend::postgresql::objects::publish_flight::{
    bytes, optional, pack_statements, row_values, Value, PACK, ROWS,
};
use crate::backend::postgresql::session::{
    attempt::nonce,
    connection::Session,
    pipeline::{Reply, Request},
    profile::barrier_leftover,
    rows,
};
use crate::history::Fused;
use crate::storage::blocks::hints::Block;
use layerfs_history::error::HistoryError;
use layerfs_history::records::{CommitOutcome, CommitRecord, CommitRequest};
use layerfs_storage::port::Publication;
use postgres::error::SqlState;
use postgres::types::ToSql;
use std::sync::atomic::Ordering;

const HEAD: &str = include_str!("../../../../sql/postgresql/fused/head.sql");
/// [`HEAD`] with the Committing Workspace's mount label.
const HEAD_HELD: &str = include_str!("../../../../sql/postgresql/fused/head_held.sql");
pub(crate) const HINTS: &str = include_str!("../../../../sql/postgresql/fused/hints.sql");
const COMMIT: &str = include_str!("../../../../sql/postgresql/fused/commit.sql");
const LINEAGE_PARENT: &str = include_str!("../../../../sql/postgresql/fused/lineage_parent.sql");
const LINEAGE_BASE: &str = include_str!("../../../../sql/postgresql/fused/lineage_base.sql");
const ADVANCE: &str = include_str!("../../../../sql/postgresql/fused/advance.sql");
const EPOCH: &str = include_str!("../../../../sql/postgresql/fused/epoch.sql");

/// All prepared statements executed by a fused Workspace Commit (#274 WS5A),
/// so `Session::prepare_mount_writes` can pipeline them in its single startup
/// prepare flight (zero extra round trips) and eliminate cold Parse RTs on the
/// first and second Workspace Commits.
pub(crate) fn texts(schema: &str) -> Vec<String> {
    [
        PACK,
        ROWS,
        HEAD,
        HEAD_HELD,
        HINTS,
        COMMIT,
        LINEAGE_PARENT,
        LINEAGE_BASE,
        ADVANCE,
        EPOCH,
    ]
    .into_iter()
    .map(|sql| sql.replace("{s}", schema))
    .collect()
}

/// What a request's refusal means, by its place in the message.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Begin,
    Packs,
    Lane,
    Head,
    Rows,
    Hints,
    Commit,
    Lineage,
    Advance,
    Epoch,
    End,
}

/// The requests of one message: each one's step, and for a statement its
/// text, values and bound bytes.
#[derive(Default)]
struct Message<'a> {
    steps: Vec<Step>,
    order: Vec<Option<usize>>,
    statements: Vec<(String, Vec<Value<'a>>, u64)>,
}

impl<'a> Message<'a> {
    fn simple(&mut self, step: Step) {
        self.steps.push(step);
        self.order.push(None);
    }
    fn statement(&mut self, step: Step, sql: String, values: Vec<Value<'a>>, bound: u64) {
        self.steps.push(step);
        self.order.push(Some(self.statements.len()));
        self.statements.push((sql, values, bound));
    }
}

/// Makes the fused Commit; see the module documentation. With `holder`, the
/// Committing Workspace's mount label, the head statement reads that label
/// too (`head_held.sql`).
pub(crate) fn commit(
    session: &Session,
    tail: Option<&Publication>,
    request: &CommitRequest,
    record: CommitRecord,
    blocks: &[Block],
    holder: Option<[u8; 16]>,
) -> Result<CommitOutcome, Fused> {
    let generation = session.incarnation.load(Ordering::SeqCst);
    if generation == 0 {
        // An open's own check has not set the fence: never fused.
        return Err(Fused::Race);
    }
    let schema = session.settings.schema.as_str();
    let qualified = |sql: &str| sql.replace("{s}", schema);
    let nonce = nonce();
    // #389 round-3 item 2: Step 1 begins the transaction and fences the
    // catalog generation; Packs and Hints run lock-free before Step::Lane
    // acquires `store_lane_shared` -> `branch_key` ahead of Rows/totals.
    let begin = format!(
        "{}; SELECT set_config('layerfs.attempt','{nonce}',true),\
         1/(catalog_incarnation={generation})::int FROM {schema}.history_meta WHERE id=1",
        session.settings.publish_begin()
    );

    let lane = format!(
        "SELECT 1/(current_setting('layerfs.attempt',true) IS NOT DISTINCT FROM '{nonce}')::int; {}",
        crate::backend::postgresql::session::profile::Settings::branch_lane_row(
            schema,
            request.branch.as_slice()
        )
    );
    let attempt: Value<'static> = Box::new(nonce.clone());
    let mut message = Message::default();
    let tail = tail.filter(|batch| {
        !(batch.packs.is_empty()
            && batch.objects.is_empty()
            && batch.inode_values.is_empty()
            && batch.signatures.is_empty()
            && batch.release_ordinals.is_none())
    });
    // #389 stage F: with per-Branch locking (no Store-wide `store_lane`),
    // sharded `store_totals` and lock-free `history_serial_seq` / `binding_hint_seq`,
    // each Branch commits in ONE pipelined transaction (1 WAL flush, shared across
    // all concurrent Branches via PostgreSQL group commit). When concurrent writers
    // hit the same daemon, `upload_pool` runs them in parallel outside the FIFO turn.
    // Keep same-Branch Commits inside one daemon strictly ordered so two
    // Workspaces on the same Branch never race each other on `upload_pool`.
    let branch_turn = session.branch_turns.turn(request.branch.as_slice());
    let mut branch_guard = branch_turn.lock().unwrap_or_else(|p| p.into_inner());
    // Decided under the turn. A peer when the writer is busy, so Commits of
    // different Branches run side by side; but a Branch that raced within the
    // hot window stays on the writer: on peers a hot Branch made about half of
    // main's Commits (#389: 16 writers on one Branch from 4 daemons).
    // A Commit inside a turn this thread holds stays on the writer, where the
    // nested-turn check applies (as for a pipelined publication).
    let parallel_branch_commit = session.upload_pool_enabled()
        && session.is_writer_busy()
        && !session.admission.held_by_caller().unwrap_or(true)
        && !crate::backend::postgresql::session::publication::BranchTurns::hot(&branch_guard);
    message.simple(Step::Begin);
    if let Some(batch) = tail {
        for (values, bound) in pack_statements(&batch.packs)? {
            message.statement(Step::Packs, qualified(PACK), with(values, &nonce), bound);
        }
    }
    if !blocks.is_empty() {
        let groups: Vec<i64> = blocks.iter().map(|block| block.group).collect();
        let bodies: Vec<Vec<u8>> = blocks.iter().map(|block| block.body.clone()).collect();
        let bound = bodies.iter().map(|body| body.len() as u64 + 8).sum();
        message.statement(
            Step::Hints,
            qualified(HINTS),
            vec![Box::new(groups), Box::new(bodies), Box::new(nonce.clone())],
            bound,
        );
    }
    // Strict lock order everywhere (#389 round-3 item 2):
    // Packs/Hints (lock-free) -> Store key shared -> Branch key -> Head ->
    // Rows/totals shards. The head is checked first under the Branch key, as
    // before #389: a writer whose head moved leaves before its rows, so a hot
    // Branch never holds its key for a publication that rolls back.
    message.simple(Step::Lane);
    let (branch, stack, base) = (
        request.branch.as_slice(),
        record.stack.as_slice(),
        request.expected_base.as_slice(),
    );
    let head = request.expected_head.map(|id| id.to_bytes().to_vec());
    let mut head_values: Vec<Value<'static>> = vec![
        bytes(branch),
        bytes(stack),
        bytes(base),
        optional(head.as_deref()),
        bytes(request.expected_root.as_bytes()),
        Box::new(nonce.clone()),
    ];
    let mut head_bound = 17 + 17 + 33 + 33 + 32 + 32;
    let (head_sql, held) = match holder {
        None => (HEAD, false),
        Some(holder) => {
            head_values.push(bytes(&holder));
            head_bound += 16;
            (HEAD_HELD, true)
        }
    };
    message.statement(Step::Head, qualified(head_sql), head_values, head_bound);
    if let Some(batch) = tail {
        let (values, bound) = row_values(batch)?;
        let mut values = with(values, &nonce);
        values.push(Box::new(false));
        message.statement(Step::Rows, qualified(ROWS), values, bound);
    }
    // The 17 row values, then the attempt (#776 R1) and the author
    // (#1104): the serial is the statement's own `next_history_serial`.
    let mut row = crate::history::commit_insert_params(&record, 0)?;
    let commit_author = row
        .pop()
        .ok_or(HistoryError::Integrity("Commit row values"))?;
    let commit_attempt = row
        .pop()
        .ok_or(HistoryError::Integrity("Commit row values"))?;
    row.truncate(17);
    let mut values: Vec<Value<'static>> = row.into_iter().map(boxed).collect();
    values.push(boxed(commit_attempt));
    values.push(boxed(commit_author));
    values.push(Box::new(nonce.clone()));
    message.statement(Step::Commit, qualified(COMMIT), values, 512);
    let id = record.id.to_bytes().to_vec();
    let (lineage, from) = match record.parent {
        Some(parent) => (LINEAGE_PARENT, parent.to_bytes().to_vec()),
        None => (LINEAGE_BASE, base.to_vec()),
    };
    message.statement(
        Step::Lineage,
        qualified(lineage),
        vec![bytes(&id), bytes(&from), Box::new(nonce.clone())],
        66,
    );
    message.statement(
        Step::Advance,
        qualified(ADVANCE),
        vec![
            bytes(&id),
            bytes(branch),
            bytes(base),
            optional(head.as_deref()),
            Box::new(nonce.clone()),
        ],
        17 + 33 + 33 + 33,
    );
    message.statement(
        Step::Epoch,
        qualified(EPOCH),
        vec![bytes(stack), attempt],
        17,
    );
    message.simple(Step::End);
    let refs: Vec<Vec<&(dyn ToSql + Sync)>> = message
        .statements
        .iter()
        .map(|(_, values, _)| values.iter().map(|value| value.as_ref()).collect())
        .collect();
    let mut requests = Vec::with_capacity(message.steps.len());
    for (step, slot) in message.steps.iter().zip(&message.order) {
        requests.push(match (slot, step) {
            (Some(at), _) => Request::Statement {
                sql: &message.statements[*at].0,
                params: &refs[*at],
                bytes: message.statements[*at].2,
            },
            (None, Step::Begin) => Request::Simple(&begin),
            (None, Step::Lane) => Request::Simple(&lane),
            (None, _) => Request::Simple("COMMIT"),
        });
    }
    let steps = &message.steps;
    // Decided while the session's lock is held: an unknown outcome
    // quarantines it before any other caller can use the connection.
    // A refused or cancelled message may have stopped between the barrier's
    // lock and unlock (#776 P6): its failure path releases a leftover key.
    let release = barrier_leftover(schema);
    let outcome = if parallel_branch_commit {
        session
            .pipeline_on_upload(true, &requests, &release, |replies, trusted| {
                let outcome = decided(decide(steps, &replies, trusted, held), trusted);
                let unknown = matches!(outcome, Err(Decision::Unknown));
                (outcome, unknown)
            })
            .map_err(|error| Fused::History(error.into()))?
    } else {
        session
            .pipeline_turn(
                &requests,
                false,
                true,
                Some(&release),
                |replies, trusted| {
                    let outcome = decided(decide(steps, &replies, trusted, held), trusted);
                    let unknown = matches!(outcome, Err(Decision::Unknown));
                    (outcome, unknown)
                },
            )
            .map_err(|error| Fused::History(error.into()))?
    };
    session.count_fused(matches!(outcome, Ok(())));
    if matches!(outcome, Err(Decision::Race)) {
        *branch_guard = Some(std::time::Instant::now());
    }
    match outcome {
        Ok(()) => Ok(CommitOutcome::Committed {
            record: Box::new(record),
            displaced: None,
        }),
        Err(Decision::Race) => Err(Fused::Race),
        Err(Decision::Refused(error)) => Err(Fused::History(error)),
        Err(Decision::Unknown) => Err(Fused::History(HistoryError::UnknownOutcome)),
    }
}

/// A race refusal on a session that is no longer trusted (a later reply of
/// the message was lost and the session quarantined): the separate path
/// would start on a writer that answers every call unknown, so the race is
/// answered as the definite refusal it is. The refusal is the server's
/// reply to a statement after an acknowledged `BEGIN`, inside the
/// transaction: that transaction aborted there, so neither its `COMMIT` nor
/// the end of the connection can have applied anything.
fn decided(outcome: Result<(), Decision>, trusted: bool) -> Result<(), Decision> {
    match outcome {
        Err(Decision::Race) if !trusted => Err(Decision::Refused(HistoryError::Conflict(
            "fused race refusal on a lost session",
        ))),
        other => other,
    }
}

/// The values of one statement followed by the attempt token.
fn with<'a>(mut values: Vec<Value<'a>>, nonce: &str) -> Vec<Value<'a>> {
    values.push(Box::new(nonce.to_owned()));
    values
}

fn boxed(param: crate::backend::seam::Param) -> Value<'static> {
    use crate::backend::seam::Param;
    match param {
        Param::I64(value) => Box::new(value),
        Param::Text(value) => Box::new(value),
        Param::Bytes(value) => Box::new(value),
        Param::OptionalBytes(value) => Box::new(value),
        Param::OptionalText(value) => Box::new(value),
    }
}

/// How a fused message ended when it did not commit.
#[derive(Debug)]
enum Decision {
    Race,
    Refused(HistoryError),
    Unknown,
}

/// The outcome of one flight's replies: the first refusal decides (module
/// documentation); `Ok` only when every request, `COMMIT` included,
/// answered without one. `rolled_back`: the session is trusted (no reply
/// lost; a partly sent flight was rolled back).
fn decide(
    steps: &[Step],
    replies: &[Result<Reply, crate::backend::postgresql::session::pipeline::Refusal>],
    rolled_back: bool,
    held: bool,
) -> Result<(), Decision> {
    if replies.len() != steps.len() {
        return Err(Decision::Unknown);
    }
    for (step, reply) in steps.iter().zip(replies) {
        let Err(refusal) = reply else { continue };
        let Some(code) = refusal.code.as_ref() else {
            // No SQLSTATE: a lost reply (`Unknown`; the session is
            // quarantined), or a request the client never sent (a definite
            // client refusal: unencodable, or after one that was). Nothing
            // after it went out, and the pipeline rolled back what did; only
            // if that ROLLBACK failed is the outcome unknown.
            return Err(match refusal.error {
                error if !refusal.sent && error != BackendError::Unknown && rolled_back => {
                    Decision::Refused(error.into())
                }
                _ => Decision::Unknown,
            });
        };
        let division = *code == SqlState::DIVISION_BY_ZERO;
        let range = *code == SqlState::NUMERIC_VALUE_OUT_OF_RANGE;
        // The held head statement's text-to-integer cast is its label's
        // refusal and its only one.
        let label = held && *code == SqlState::INVALID_TEXT_REPRESENTATION;
        return Err(match step {
            Step::Begin if division => Decision::Refused(HistoryError::StaleStore),
            Step::Head if division => Decision::Race,
            Step::Head if range => Decision::Refused(HistoryError::Conflict("project epoch")),
            Step::Head if label => Decision::Refused(crate::gc::fence::HOLDER_GONE),
            Step::Rows if division => Decision::Race,
            Step::Rows if range => Decision::Refused(HistoryError::Integrity("persistence")),
            Step::Commit | Step::Lineage | Step::Advance if division => Decision::Race,
            Step::Epoch if division => Decision::Refused(HistoryError::Conflict("project epoch")),
            _ if *code == SqlState::IN_FAILED_SQL_TRANSACTION => Decision::Unknown,
            _ => match rows::sqlstate(code.code()) {
                BackendError::Unknown => Decision::Unknown,
                error => Decision::Refused(error.into()),
            },
        });
    }
    Ok(())
}
