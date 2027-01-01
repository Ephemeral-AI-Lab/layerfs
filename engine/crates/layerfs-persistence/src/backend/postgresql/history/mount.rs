//! A Workspace mount's admission on PostgreSQL as one pipelined message
//! (#768 step B), and the statements a mount and an unmount send, prepared
//! when a session opens so neither call prepares one.
//!
//! The message, after the snapshot read (its own autocommit statement):
//!
//! 1. `BEGIN READ COMMITTED`; `SET LOCAL` search_path, synchronous_commit
//!    and lock_timeout; `set_config('layerfs.attempt', nonce, true)` and the
//!    generation fence `1/(catalog_incarnation = G)` (simple text, as the
//!    fused Commit begins).
//! 2. The session keys, all or none (`sql/postgresql/mount/lock.sql`): every
//!    key tried; any refused, the granted ones given back in the statement
//!    before it fails. A session lock outlives the transaction, so the keys
//!    are held from here whatever the transaction does.
//! 3. The intent, inserted only when the Branch exists and no live operation
//!    conflicts in its scope (`sql/postgresql/mount/insert.sql`, built from
//!    the texts the statement-by-statement registration runs), else it fails.
//! 4. `COMMIT` (simple text).
//! 5. The bound node's markers (`paths_node_markers`, fenced autocommit),
//!    only when asked: after the intent committed, on the same connection,
//!    so a removal that committed first is seen and one after it meets the
//!    intent, as the separate read after the registration did.
//!
//! Every statement of the transaction checks the attempt token: if `BEGIN`
//! failed and a statement ran on its own, it takes no key and writes no row.
//! Each request ends in its own `Sync`, so a refusal leaves the rest of the
//! transaction answering `25P02` and the `COMMIT` rolls it back; the first
//! refusal decides:
//!
//! | Request | Refusal | Outcome |
//! | --- | --- | --- |
//! | 1 | `22012` (generation moved) | `StaleStore`, no key taken |
//! | 1 | `55P03` (the lock timeout, on `history_meta`) | `Busy`, no key taken |
//! | 1 | another definite SQLSTATE | [`Admission::Released`]: no key taken |
//! | 2 | `22012` (a key refused) | [`Admission::Released`]: no key held |
//! | 2 | `22003` (another backend, §5.2 item 34) | `Unsupported`, no key taken |
//! | 2 | any other | unknown: the keys it took are unknown |
//! | 3, 4 | a definite SQLSTATE (`rows::sqlstate`) | [`Admission::Holding`]: the keys are held |
//! | 5 | a definite SQLSTATE | admitted, markers not read |
//! | any | a SQLSTATE without a definite rule, `25P02` first, or no reply | unknown, the session quarantined |
//!
//! A reply lost after the `COMMIT` went out, the markers' included, is an
//! unknown outcome although the intent may have committed. The writer is
//! quarantined and nothing is resent; the admission records the op as an
//! orphan (`Session::note_orphan`) inside that turn, and the writer's reopen
//! deletes a row left behind, with the owner release's generation-checked
//! statement, once the old backend is proven gone (`session/reopen.rs`).
//! Until then the row refuses `branch.remove` and compaction
//! (`MountsActive`). Before step B a lost markers reply was the reader's and
//! left the writer able to release the row.
//!
//! A refusal whose session lost a later reply (quarantined, its connection
//! closed, so the server holds none of its keys) is a definite `Conflict`:
//! the transaction aborted at the refusal, and the caller's separate path
//! cannot run on that session. The outcome is decided, and an unknown one
//! quarantines the session, while the session's lock is still held
//! (`Session::decided_turn`).
use super::super::session::attempt::nonce;
use super::statements;
use crate::backend::error::{BackendError, TRANSACTION_POOLED};
use crate::backend::postgresql::{
    metadata::{
        allocation::{alone_sql, give_back_sql},
        chains, locations,
        signatures::signatures_sql,
        values,
    },
    objects::read,
    session::{
        connection::{Session, SessionKey},
        pipeline::{Refusal, Reply, Request},
        prepare::fenced,
        rows,
    },
};
use crate::backend::seam::{Record, Value};
use layerfs_history::error::HistoryError;
use postgres::error::SqlState;
use postgres::types::ToSql;
use std::sync::atomic::Ordering;

const LOCK: &str = include_str!("../../../../sql/postgresql/mount/lock.sql");
const INSERT: &str = include_str!("../../../../sql/postgresql/mount/insert.sql");

/// One shipped statement as a subquery: without its closing `;`.
fn subquery(sql: &str) -> &str {
    let sql = sql.trim_end();
    sql.strip_suffix(';').unwrap_or(sql)
}

/// The intent insert of the message: [`INSERT`] with the Branch probe
/// (`branch_branch_by_id`, its `$1` renumbered to the message's `$2`) and
/// the conflict scan (`gc_intent_ops_branch`, unchanged) the
/// statement-by-statement registration runs, so the rule is written once.
pub(crate) fn insert_sql() -> Result<String, BackendError> {
    let branch = statements::statement("branch_branch_by_id")?;
    if branch.contains("$2") || branch.matches("$1").count() != 1 {
        return Err(BackendError::Integrity);
    }
    let conflicts = statements::statement("gc_intent_ops_branch")?;
    Ok(INSERT
        .replace("{branch}", &subquery(branch).replace("$1", "$2"))
        .replace("{conflicts}", subquery(conflicts)))
}

/// A fenced autocommit read of one schema-qualified statement.
fn qualified(key: &str, schema: &str) -> Result<String, BackendError> {
    let sql = statements::qualified(key).ok_or(BackendError::Integrity)?;
    Ok(fenced(&sql.replace("{s}", schema), schema))
}

/// The writer's statements of a mount and of the owner's release: the
/// snapshot by Branch id or by name and the message's lock, insert and
/// markers; the statement-by-statement registration a refusal falls back to
/// (the session keys taken and given back, the Branch probe, the conflict
/// scan, the intent insert); and the release's `DELETE` and its unlock.
pub(crate) fn writer_texts(schema: &str) -> Result<Vec<String>, BackendError> {
    let mut texts = Vec::new();
    for key in [
        "branch_snapshot",
        "branch_snapshot_named",
        "paths_node_markers",
    ] {
        texts.push(qualified(key, schema)?);
    }
    texts.push(LOCK.to_owned());
    texts.push(insert_sql()?);
    for key in [
        "gc_lock_session",
        "gc_unlock_session",
        "gc_intent_release_owner",
    ] {
        let sql = statements::bare(key).ok_or(BackendError::Integrity)?;
        texts.push(sql.replace("{s}", schema));
    }
    for key in [
        "branch_branch_by_id",
        "gc_intent_ops_branch",
        "gc_intent_insert",
    ] {
        texts.push(statements::statement(key)?.to_owned());
    }
    texts.push(super::release::unlock_sql(schema));
    Ok(texts)
}

/// What a change of files sends on the writer's session: the inode
/// reservation, the block allocation, the statements of the fused Commit, and
/// the reads of its Save and of the node it follows. A file call prepares
/// them when it binds its first private Workspace, a daemon with
/// [`commit_texts`].
pub(crate) fn change_texts(schema: &str) -> Result<Vec<String>, BackendError> {
    let mut texts = vec![super::reserve::text(schema)];
    texts.extend([alone_sql(schema), give_back_sql(schema)]);
    texts.extend(super::fused::texts(schema));
    let reads = [
        chains::ROOTS.replace("{schema}", schema),
        chains::PACKS.replace("{schema}", schema),
        read::head_sql(schema),
        read::ranges_sql(schema),
        read::classified_sql(schema),
        values::values_sql(schema),
        signatures_sql(schema),
    ];
    texts.extend(reads.iter().map(|sql| fenced(sql, schema)));
    for key in ["commit_commit_by_id", "layerstack_layer_by_id"] {
        texts.push(qualified(key, schema)?);
    }
    Ok(texts)
}

/// What a daemon's Commits send on the writer's session: a change of files
/// ([`change_texts`]), the captured pages' packs, the digests' rows, and the
/// Branch head (`branch_snapshot`). The head read stays on the writer, not the
/// mount admission peer (#862), so it never queues behind a mount, and a
/// quarantined writer reopens (ending its lost backends) before it reads.
pub(crate) fn commit_texts(schema: &str) -> Result<Vec<String>, BackendError> {
    let mut texts = vec![qualified("branch_snapshot", schema)?];
    texts.extend(change_texts(schema)?);
    for packs in [chains::WHOLE_PACKS, chains::WHOLE_PACKS_ALL] {
        texts.push(with_roots(packs, schema));
    }
    for key in ["digest_insert_rows", "digest_roots"] {
        if let Some(sql) = statements::arrays(key) {
            texts.push(sql.replace("{s}", schema));
        }
    }
    Ok(texts)
}

/// The chain statement that also returns `packs`, a fenced autocommit read.
pub(crate) fn with_roots(packs: &str, schema: &str) -> String {
    let joined = format!("{}\n{packs}", chains::ROOTS);
    fenced(&joined.replace("{schema}", schema), schema)
}

fn base_call_texts(schema: &str) -> Vec<String> {
    vec![
        fenced(&chains::ROOTS.replace("{schema}", schema), schema),
        with_roots(chains::WHOLE_PACKS_ALL, schema),
        fenced(&read::ranges_sql(schema), schema),
        fenced(&values::values_sql(schema), schema),
        fenced(&chains::PACKS.replace("{schema}", schema), schema),
    ]
}

fn extra_call_texts(schema: &str) -> Vec<String> {
    vec![
        fenced(&locations::places_sql(schema), schema),
        fenced(&read::visit_sql(schema), schema),
        fenced(&read::ranged_sql(schema), schema),
        fenced(&read::head_sql(schema), schema),
        fenced(&read::read_sql(schema), schema),
        fenced(&read::classified_sql(schema), schema),
    ]
}

/// What the demands of a mount's reader send for objects: those of a call's
/// session, and the locate that brings chunk groups. A Workspace's snapshot
/// and markers are the writer's.
///
/// Keep the first six entries aligned with `internals::postgresql_kept_texts`.
pub(crate) fn reader_texts(schema: &str) -> Vec<String> {
    let mut texts = base_call_texts(schema);
    texts.push(with_roots(chains::CARRIED_PACKS, schema));
    texts.extend(extra_call_texts(schema));
    texts
}

/// What a session's demands for objects send, each a fenced autocommit read:
/// the chain locates, the pack ranges, the inode value blocks, the pack
/// directories, and the scan/place/range/read statements.
pub(crate) fn call_texts(schema: &str) -> Vec<String> {
    let mut texts = base_call_texts(schema);
    texts.extend(extra_call_texts(schema));
    texts
}

impl Session {
    /// Prepares what the writer sends for a change of files
    /// ([`change_texts`]) in one flight, which the SDK's first file-changing
    /// call asks for (#818 W4).
    pub(crate) fn prepare_sdk_writes(&self) -> Result<(), BackendError> {
        self.prepare(&change_texts(&self.settings.schema)?)?;
        // A reopened writer prepares them again (`Session::reopen`).
        self.sdk_writes.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Prepares a daemon's Commit statements on the writer ([`commit_texts`])
    /// and opens the mount admission peer, whose check prepares the mount and
    /// unmount statements (#768, #862 Option C), so mounts pay zero connects
    /// and zero prepares.
    pub(crate) fn prepare_mount_writes(&self) -> Result<(), BackendError> {
        // #274 WS5A: one startup prepare flight (1 RTT) eliminates the cold
        // Parse round trips of the first and second Commits.
        self.prepare(&commit_texts(&self.settings.schema)?)?;
        // A reopened writer prepares them again (`Session::reopen`).
        self.commit_reads.store(true, Ordering::SeqCst);
        self.mount_session()?;
        // A pooler probe deferred to the peer's first query (a selection that
        // mounts) that an earlier peer never ran runs now, on its own
        // connection, before any mount.
        let pending = self
            .pending_pooler_probe
            .lock()
            .map_err(|_| BackendError::Unknown)?
            .take();
        if let Some((opened_pid, nonce)) = pending {
            self.probe_transaction_pooler(opened_pid, &nonce)?;
        }
        Ok(())
    }
}

/// One mount intent's row, as `gc_intent_insert` binds it.
pub(crate) struct IntentRow {
    pub(crate) op_id: Vec<u8>,
    pub(crate) project_id: Vec<u8>,
    pub(crate) branch_id: Vec<u8>,
    pub(crate) kind: &'static str,
    pub(crate) scope_kind: &'static str,
    pub(crate) workspace: Option<String>,
    pub(crate) sandbox: Option<String>,
    pub(crate) machine: Option<String>,
    pub(crate) project: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) owner_runtime: Option<String>,
    pub(crate) owner_boot: Option<String>,
    pub(crate) state: &'static str,
    pub(crate) uncertain: i64,
    pub(crate) phase: Option<String>,
    pub(crate) evidence: Option<String>,
    pub(crate) updated_ms: i64,
}

/// How one admission message ended.
pub(crate) enum Admission {
    /// The intent committed and the keys are held. The markers' rows, their
    /// fence column removed, when they were asked for and read at the
    /// session's generation.
    Admitted(Option<Vec<Record>>),
    /// A definite refusal after the keys were granted: nothing was written
    /// and the session still holds every key.
    Holding,
    /// A definite refusal before any key was held (the lock statement
    /// refused a key and gave back its grants, or the transaction's `BEGIN`
    /// batch failed): nothing was written and no key is held.
    Released,
    /// A refusal reported as it is: `StaleStore`, `Busy` for a lock timeout
    /// in the `BEGIN` batch (the statement-by-statement registration's key
    /// statement has no lock timeout, so falling back would wait as long as
    /// the lock is held), a pooled connection, or a refusal on a session
    /// that lost a later reply. Nothing written, no key held.
    Refused(HistoryError),
    /// Unknown; the session is quarantined.
    Unknown,
}

/// What a request's refusal means, by its place in the message.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Begin,
    Lock,
    Insert,
    Commit,
    Markers,
}

/// Sends one mount admission (see the module documentation) for `row`
/// with `keys`, and with `markers` (`(node, stack)`) its markers read.
/// `Err` only when nothing was sent, or the session has no generation yet
/// (an open's own check), which the caller registers separately.
pub(crate) fn admit(
    session: &Session,
    keys: &[SessionKey],
    row: &IntentRow,
    markers: Option<(&[u8], &[u8])>,
    settle: impl FnOnce(&Admission),
) -> Result<(Admission, u64), BackendError> {
    let generation = session.incarnation.load(Ordering::SeqCst);
    if generation == 0 {
        return Err(BackendError::Integrity);
    }
    let schema = session.settings.schema.as_str();
    let nonce = nonce();
    let begin = format!(
        "{}; SELECT set_config('layerfs.attempt','{nonce}',true),\
         1/(catalog_incarnation={generation})::int FROM {schema}.history_meta WHERE id=1",
        session.settings.publish_begin()
    );
    let (ids, modes): (Vec<i64>, Vec<bool>) = keys.iter().copied().unzip();
    let insert = insert_sql()?;
    let markers_sql = qualified("paths_node_markers", schema)?;
    // The insert names its tables as the transaction's `search_path`
    // resolves them: the flight prepares a statement not yet cached inside
    // a read transaction with that `search_path`, in its own turn (one
    // round trip; none when all are cached). The backend the keys must be
    // on is read in that turn, after a quarantined writer reopened, and
    // `settle` records what the session now holds before the turn ends.
    let (admission, epoch) = session.decided_turn(|turn| {
        turn.ready()?;
        let pid = session.backend_pid.load(Ordering::SeqCst);
        let lock_params: [&(dyn ToSql + Sync); 4] = [&ids, &modes, &pid, &nonce];
        let insert_params: [&(dyn ToSql + Sync); 18] = [
            &row.project_id,
            &row.branch_id,
            &row.op_id,
            &row.kind,
            &row.scope_kind,
            &row.workspace,
            &row.sandbox,
            &row.machine,
            &row.project,
            &row.branch,
            &row.owner_runtime,
            &row.owner_boot,
            &row.state,
            &row.uncertain,
            &row.phase,
            &row.evidence,
            &row.updated_ms,
            &nonce,
        ];
        let (node, stack) = markers.unwrap_or_default();
        let markers_params: [&(dyn ToSql + Sync); 2] = [&node, &stack];
        let mut steps = vec![Step::Begin, Step::Lock, Step::Insert, Step::Commit];
        let mut requests = vec![
            Request::Simple(&begin),
            Request::Statement {
                sql: LOCK,
                params: &lock_params,
                bytes: 9 * ids.len() as u64 + 8 + 32,
            },
            Request::Statement {
                sql: &insert,
                params: &insert_params,
                bytes: 512,
            },
            Request::Simple("COMMIT"),
        ];
        if markers.is_some() {
            steps.push(Step::Markers);
            requests.push(Request::Statement {
                sql: &markers_sql,
                params: &markers_params,
                bytes: 34,
            });
        }
        let admission = turn.send(&requests, |replies, trusted| {
            let admission = decide(session, &steps, replies, trusted, generation);
            let quarantine = matches!(
                admission,
                Admission::Unknown | Admission::Refused(HistoryError::Unsupported(_))
            );
            (admission, quarantine)
        })?;
        settle(&admission);
        Ok((admission, turn.epoch()))
    })?;
    session.count_fused(matches!(admission, Admission::Admitted(_)));
    Ok((admission, epoch))
}

/// The outcome of one message's replies: the first refusal decides (module
/// documentation). `trusted`: no reply was lost, and a partly sent message
/// was rolled back.
fn decide(
    session: &Session,
    steps: &[Step],
    replies: Vec<Result<Reply, Refusal>>,
    trusted: bool,
    generation: u64,
) -> Admission {
    if replies.len() != steps.len() {
        return Admission::Unknown;
    }
    let mut locked = false;
    let mut markers = None;
    for (step, reply) in steps.iter().zip(replies) {
        let refusal = match reply {
            Ok(Reply::Rows(found)) => {
                match step {
                    Step::Lock => {
                        let pid = found.first().and_then(|row| row.try_get::<_, i64>(0).ok());
                        // The statement checked the session's backend; a
                        // reply that names none, or another, is not a held
                        // key this session can account for.
                        if !pid.is_some_and(|pid| session.note_backend(pid)) {
                            return Admission::Unknown;
                        }
                        locked = true;
                    }
                    Step::Markers => markers = fence(&found, generation),
                    _ => {}
                }
                continue;
            }
            Ok(Reply::Messages(_)) => continue,
            Err(refusal) => refusal,
        };
        let Some(code) = refusal.code.as_ref() else {
            // No SQLSTATE: a lost reply (the session is quarantined), or a
            // request the client never sent: nothing after it went out and
            // the pipeline rolled back what did.
            let definite = !refusal.sent && refusal.error != BackendError::Unknown && trusted;
            return match (definite, step) {
                (true, Step::Markers) => Admission::Admitted(None),
                (true, _) if locked => Admission::Holding,
                (true, _) => Admission::Released,
                (false, _) => Admission::Unknown,
            };
        };
        if *code == SqlState::IN_FAILED_SQL_TRANSACTION {
            return Admission::Unknown;
        }
        let division = *code == SqlState::DIVISION_BY_ZERO;
        let range = *code == SqlState::NUMERIC_VALUE_OUT_OF_RANGE;
        // A SQLSTATE without a definite rule (a terminated backend, a
        // shutdown, an internal failure) leaves the outcome unknown.
        let definite = rows::sqlstate(code.code()) != BackendError::Unknown;
        let outcome = match step {
            Step::Begin if division => Admission::Refused(HistoryError::StaleStore),
            Step::Begin if *code == SqlState::LOCK_NOT_AVAILABLE => {
                Admission::Refused(BackendError::Busy.into())
            }
            Step::Lock if division => Admission::Released,
            Step::Lock if range => {
                Admission::Refused(HistoryError::Unsupported(TRANSACTION_POOLED))
            }
            Step::Lock => Admission::Unknown,
            _ if !definite => Admission::Unknown,
            Step::Begin => Admission::Released,
            Step::Insert | Step::Commit => Admission::Holding,
            Step::Markers => Admission::Admitted(None),
        };
        // A lost later reply closed the connection: the keys went with it
        // and no separate path can run on the session.
        return match outcome {
            Admission::Holding | Admission::Released if !trusted => Admission::Refused(
                HistoryError::Conflict("mount admission refusal on a lost session"),
            ),
            outcome => outcome,
        };
    }
    Admission::Admitted(markers)
}

/// The markers' rows with their fence column checked against `generation`
/// and removed; `None` when a row cannot be read or names another
/// generation (the caller then reads the markers itself).
fn fence(found: &[postgres::Row], generation: u64) -> Option<Vec<Record>> {
    let mut records = Vec::with_capacity(found.len());
    for row in found {
        let mut record = rows::record(row).ok()?;
        match record.cells.pop() {
            Some(Value::Integer(seen)) if seen > 0 && seen as u64 == generation => {}
            _ => return None,
        }
        records.push(record);
    }
    Some(records)
}
