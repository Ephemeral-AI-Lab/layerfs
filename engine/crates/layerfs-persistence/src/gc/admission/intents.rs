//! Store-side admission for the four GC calls (spec §5).
//!
//! Admission is one Store-DB table and, on SQLite, two short
//! `BEGIN IMMEDIATE` transactions: a mount/Init/merge registers a shared
//! intent, a removal scans the intents in its scope and then writes its
//! marker in the same write transaction, and a compaction registers an
//! exclusive Store intent. A live mount refuses a removal with
//! `MountsActive`; a live operation refuses a mount or another removal with
//! `Busy`; a dead, uncertain owner is `Unresolved`, while a dead, certain one
//! is adopted.
//!
//! A merge registers at project scope, so every mount, Init, removal and
//! compaction in the project sees it. Two merges conflict only when they name
//! the same target Branch: merges into different Branches share the project,
//! since each publishes under the epoch fence with a compare-and-set on its
//! target head (`HeadMoved`) or name (`NameTaken`) (#776 G3).
//!
//! The place adds a second authority: an intent that records a machine
//! incarnation or a Sandbox generation is classified from the bounded
//! `PlaceView` the control layer supplies (and, for a name the view does not
//! carry, from the current records the admitted call itself carries). The
//! control layer reads its home once for the call; this engine opens no home
//! file. A recorded value older than the current one is dead; a recorded
//! value newer than the current one (a home restore) is uncertain, never
//! dead; a value another home minted is no evidence. The
//! owner's namespace/boot evidence always applies as it did before place
//! evidence existed: an owner it proves gone is dead, and place evidence only
//! adds proofs of death. A mount registration settles only the conflicting
//! intents its own scope scan finds, as before; the rows a restarted worker's
//! predecessor left are settled by the worker-start reconcile or by a later
//! removal's or compaction's admission.
//!
//! PostgreSQL adds transaction-scoped advisory keys to a removal's marker
//! transaction and session-scoped shared keys to a mount, so a removal on one
//! machine sees a mount on another. Its `gc_intent` rows carry the same
//! ownership evidence for `MountsActive`/`Busy`/`Unresolved` reports.

pub(super) use crate::backend::{error::BackendError, seam::Param, Engine};
pub(super) use crate::history::provider::HistoryProvider;
pub(super) use crate::history::statement::{
    rows::{cell, one, unsigned},
    transaction::Transaction,
};
pub(super) use crate::history::{counters::position, graph::branch, graph::layerstack};
pub(super) use crate::history::{index::paths, params, place_evidence, place_tokens};
pub(super) use layerfs_history::catalog::path::trace_key;
pub(super) use layerfs_history::error::{
    GcHolder, HistoryError, HistoryResult, Missing, MountHolders, OpConflict,
};
pub(super) use layerfs_history::identity::{BranchId, CatalogId, LayerStackId};
pub(super) use layerfs_history::records::{
    GcAuditAfter, GcAuditPage, GcBranchAuditPage, GcDeletion, GcIntent, GcIntentDone, GcIntentKind,
    GcReconcile, GcScopeKind, PathRemovalKind, PathRemovalOutcome, PathRemovalRequest,
};
pub(super) use layerfs_history::{Liveness, MAXIMUM_AUDIT_PAGE};
pub(super) use std::time::{SystemTime, UNIX_EPOCH};

pub(super) use super::advisory::{session_lock, session_unlock, session_unlock_op};
pub(crate) use super::authority::{liveness, reconcile_machine, release, release_done};
pub(crate) use super::mount::{
    one_message, register, register_mount, register_separately, separately_refuses,
};
pub(crate) use super::place::PlaceView;
pub use super::place::{has_place_view, with_place_view};
pub(crate) use super::removal::{delete_stack, intents, remove_branch, remove_path};
pub(super) use crate::backend::postgresql::session::transaction::Mode;

const INSERT: &str = "gc_intent_insert";
const RELEASE: &str = "gc_intent_release";
pub(super) const RELEASE_DONE: &str = "gc_intent_release_done";
const UNCERTAIN: &str = "gc_intent_uncertain";
pub(super) const LIST: &str = "gc_intent_list";
const OPS_BRANCH: &str = "gc_intent_ops_branch";
const OPS_PROJECT: &str = "gc_intent_ops_project";
const OPS_STORE: &str = "gc_intent_ops_store";
pub(super) const ALL_BRANCH: &str = "gc_intent_all_branch";
pub(super) const ALL_PROJECT: &str = "gc_intent_all_project";
const ALL_STORE: &str = "gc_intent_all_store";
pub(super) const MACHINE_INTENTS: &str = "gc_intent_list_machine";

/// The live intents of one Sandbox at `machine`, including the rows that name
/// no machine (a partial place): design D's fresh per-generation read
/// (#848 §7.12) must see a row it cannot attribute, or it would read an empty
/// set and delete the record of a live intent.
pub(super) const SANDBOX_INTENTS: &str = "gc_intent_list_name";
const DONE: &str = "gc_intent_done";
const DONE_BRANCH: &str = "gc_intent_done_branch";
pub(super) const DONE_CAP: &str = "gc_intent_done_cap";
pub(super) const DONE_NEWEST: &str = "gc_intent_done_newest";

const EPOCH_LOCK: &str = "gc_epoch_lock";

/// Design D's name key kind (`hash(catalog, sandbox)`, #848 §6.5).
pub(super) const NAME_KIND: u8 = 5;
const LOCK_XACT_SHARED: &str = "gc_lock_xact_shared";
const LOCK_XACT_EXCLUSIVE: &str = "gc_lock_xact_exclusive";

/// True when this provider is backed by PostgreSQL.
pub(super) fn postgres(provider: &HistoryProvider) -> bool {
    matches!(provider.engine, Engine::Postgres(_))
}

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn kind_of(text: &str) -> HistoryResult<GcIntentKind> {
    Ok(match text {
        "mount" => GcIntentKind::Mount,
        "init" => GcIntentKind::Init,
        "merge" => GcIntentKind::Merge,
        "removal" => GcIntentKind::Removal,
        "compaction" => GcIntentKind::Compaction,
        _ => return Err(HistoryError::Integrity("gc intent kind")),
    })
}

fn scope_of(text: &str) -> HistoryResult<GcScopeKind> {
    Ok(match text {
        "store" => GcScopeKind::Store,
        "project" => GcScopeKind::Project,
        "branch" => GcScopeKind::Branch,
        _ => return Err(HistoryError::Integrity("gc intent scope")),
    })
}

fn workspace_of(text: Option<String>) -> HistoryResult<Option<[u8; 32]>> {
    let Some(text) = text else {
        return Ok(None);
    };
    if text.len() != 64 {
        return Err(HistoryError::Integrity("gc intent workspace"));
    }
    let mut body = [0u8; 32];
    for (index, pair) in text.as_bytes().chunks_exact(2).enumerate() {
        let digit = |byte: u8| -> HistoryResult<u8> {
            match byte {
                b'0'..=b'9' => Ok(byte - b'0'),
                b'a'..=b'f' => Ok(byte - b'a' + 10),
                b'A'..=b'F' => Ok(byte - b'A' + 10),
                _ => Err(HistoryError::Integrity("gc intent workspace")),
            }
        };
        body[index] = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Ok(Some(body))
}

/// Decodes the fifteen columns every intent query returns, in order: op_id,
/// kind, scope_kind, scope_id, workspace, sandbox, machine, project, branch,
/// owner_runtime, owner_boot, state, uncertain, phase, evidence (place tokens).
pub(super) fn intent_row(row: &crate::backend::seam::Record) -> HistoryResult<GcIntent> {
    let op_id: Vec<u8> = cell(row, 0)?;
    let op_id: [u8; 16] = op_id
        .as_slice()
        .try_into()
        .map_err(|_| HistoryError::Integrity("gc intent op_id"))?;
    let state: String = cell(row, 11)?;
    let uncertain_flag: i64 = cell(row, 12)?;
    let (machine_incarnation, sandbox_generation) = place_tokens(cell(row, 14)?);
    Ok(GcIntent {
        op_id,
        kind: kind_of(&cell::<String>(row, 1)?)?,
        scope_kind: scope_of(&cell::<String>(row, 2)?)?,
        scope_id: cell(row, 3)?,
        workspace: workspace_of(cell::<Option<String>>(row, 4)?)?,
        sandbox: cell(row, 5)?,
        machine: cell(row, 6)?,
        project: cell(row, 7)?,
        branch: cell(row, 8)?,
        owner_runtime: cell(row, 9)?,
        owner_boot: cell(row, 10)?,
        project_id: None,
        phase: cell(row, 13)?,
        machine_incarnation,
        sandbox_generation,
        uncertain: state == "uncertain" || uncertain_flag != 0,
    })
}

/// Decodes one retained `done` row: op_id, kind, scope_kind, scope_id,
/// project, branch, machine, sandbox, phase, evidence, updated_ms.
fn done_row(row: &crate::backend::seam::Record) -> HistoryResult<GcIntentDone> {
    let op_id: Vec<u8> = cell(row, 0)?;
    let op_id: [u8; 16] = op_id
        .as_slice()
        .try_into()
        .map_err(|_| HistoryError::Integrity("gc intent op_id"))?;
    Ok(GcIntentDone {
        op_id,
        kind: kind_of(&cell::<String>(row, 1)?)?,
        scope_kind: scope_of(&cell::<String>(row, 2)?)?,
        scope_id: cell(row, 3)?,
        project: cell(row, 4)?,
        branch: cell(row, 5)?,
        machine: cell(row, 6)?,
        sandbox: cell(row, 7)?,
        phase: cell(row, 8)?,
        evidence: cell(row, 9)?,
        updated_ms: cell(row, 10)?,
    })
}

fn entity(intent: &GcIntent) -> String {
    match (&intent.project, &intent.branch, intent.scope_kind) {
        (_, Some(branch), _) => branch.clone(),
        (Some(project), None, _) => project.clone(),
        (None, None, GcScopeKind::Store) => "store".to_owned(),
        (None, None, _) => hex(&intent.scope_id),
    }
}

pub(super) fn holder(intent: &GcIntent) -> GcHolder {
    GcHolder {
        kind: intent.kind,
        entity: entity(intent),
        workspace: intent.workspace.as_ref().map(|bytes| hex(bytes)),
        sandbox: intent.sandbox.clone(),
        machine: intent.machine.clone(),
        op: hex(&intent.op_id),
    }
}

pub(super) fn conflict(intent: &GcIntent) -> OpConflict {
    OpConflict::new(
        intent.kind,
        intent.scope_kind,
        entity(intent),
        intent.phase.clone(),
        hex(&intent.op_id),
        intent.uncertain,
    )
}

/// This process's PID-namespace inode, when the platform names one. A pid
/// is only meaningful inside the namespace that wrote it.
pub(crate) fn current_namespace() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let target = std::fs::read_link("/proc/self/ns/pid").ok()?;
        let text = target.to_str()?;
        text.strip_prefix("pid:[")?.strip_suffix(']')?.parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// This boot's id, parsed from the kernel's textual form.
fn current_boot() -> Option<u128> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        u128::from_str_radix(text.trim().replace('-', "").as_str(), 16).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The state letter and start time `/proc/<pid>/stat` names, when it exists.
fn process_stat(pid: u32) -> Option<(u8, u64)> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = text.rsplit_once(')')?.1.trim_start();
        let mut fields = rest.split_whitespace();
        let state = fields.next()?.as_bytes().first().copied()?;
        // The fields after `state` are ppid, pgrp, session, tty_nr, tpgid,
        // flags, minflt, cminflt, majflt, cmajflt, utime, stime, cutime,
        // cstime, priority, nice, num_threads, itrealvalue, starttime.
        let start = fields.nth(18)?.parse().ok()?;
        Some((state, start))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// The pid, start time and PID namespace an `owner_runtime` token names.
fn parse_runtime(text: &str) -> Option<(u32, u64, Option<u64>)> {
    let body = text.strip_prefix("pid:")?;
    let (facts, namespace) = match body.split_once("@ns:") {
        Some((facts, namespace)) => (facts, Some(namespace.parse().ok()?)),
        None => (body, None),
    };
    let (pid, start) = facts.split_once('@')?;
    Some((pid.parse().ok()?, start.parse().ok()?, namespace))
}

/// The boot id an `owner_boot` token names, before its unique suffix.
fn parse_boot(text: &str) -> Option<u128> {
    u128::from_str_radix(text.strip_prefix("boot:")?.split(':').next()?, 16).ok()
}

/// This machine's owner evidence, captured once per admission: this boot and
/// this process's PID namespace. Read once and compared per intent, so the
/// check is bounded (one small read per admission, one `/proc` stat per
/// same-namespace owner) and never scans the process table.
pub(crate) struct OwnerView {
    boot: Option<u128>,
    namespace: Option<u64>,
}

impl OwnerView {
    pub(crate) fn now() -> Self {
        Self {
            boot: current_boot(),
            namespace: current_namespace(),
        }
    }

    /// True only when this process can prove `intent`'s owner is gone.
    ///
    /// A `machine.stop` or provider SIGKILL leaves the intent row behind, and
    /// the recorded `(pid, start, namespace)` is meaningful only in its own
    /// kernel:
    /// - another boot of a local SQLite Store cannot still run: a SQLite Store
    ///   is admitted only by processes on the machine that holds the file, so
    ///   after that machine reboots every recorded owner is gone and its
    ///   intents are adopted;
    /// - another boot of a shared PostgreSQL Store may be a different machine
    ///   that still runs the owner, and a different PID namespace on this boot
    ///   may belong to a live Sandbox this process cannot inspect soundly
    ///   (`/proc` may be a namespace view, and another user's processes may be
    ///   unreadable). Both stay conservatively live: never adopted, still
    ///   reported as a holder with its `sandbox`, `machine` and `op`, until
    ///   its owner releases it or an operator settles it with
    ///   `gc_mark_uncertain` and `gc_release`.
    pub(crate) fn dead(&self, intent: &GcIntent, shared_store: bool) -> bool {
        self.owner_dead(
            intent.owner_runtime.as_deref(),
            intent.owner_boot.as_deref(),
            shared_store,
        )
    }

    /// True only when this process can prove the owner named by the recorded
    /// `runtime` and `boot` tokens is gone. `dead` applies the same rule to an
    /// intent; a shared Store's conservative treatment of another boot or
    /// PID namespace is described there.
    pub(crate) fn owner_dead(
        &self,
        runtime: Option<&str>,
        boot: Option<&str>,
        shared_store: bool,
    ) -> bool {
        let (Some(runtime), Some(boot)) = (runtime, boot) else {
            return false;
        };
        let Some((pid, start, Some(namespace))) = parse_runtime(runtime) else {
            return false;
        };
        // A writer that could not read its boot id records `boot:unknown`
        // (earlier builds wrote a zero id): no boot evidence, so no proof.
        let Some(recorded_boot) = parse_boot(boot).filter(|boot| *boot != 0) else {
            return false;
        };
        let Some(here) = self.boot else {
            return false;
        };
        if recorded_boot != here {
            return !shared_store;
        }
        // Another namespace is not probed: this `/proc` may be one namespace's
        // view and another user's processes may be unreadable, so absence
        // there is not proof of death. Conservative and bounded: only this
        // process's own namespace is checked.
        if self.namespace != Some(namespace) {
            return false;
        }
        // A start of 0 is one the writer could not read: a running process
        // under the pid is then no proof either way (#776 G2). An absent or
        // ended pid still proves the owner gone, whatever its start.
        match process_stat(pid) {
            Some((state, observed)) => {
                matches!(state, b'Z' | b'X' | b'x') || (start != 0 && observed != start)
            }
            None => true,
        }
    }
}

/// Adopts the rows whose place authority proves them dead and that are not
/// uncertain: their operation cannot still be running, so their intent is
/// deleted and does not hold the scope. A place the view finds uncertain is
/// kept and reported `Unresolved`; an uncertain row stays until its owner
/// settles it.
pub(super) fn settle_dead(
    tx: &Transaction<'_>,
    found: Vec<GcIntent>,
    shared_store: bool,
    owners: &OwnerView,
    place: &mut PlaceView,
) -> HistoryResult<Vec<GcIntent>> {
    let mut live = Vec::with_capacity(found.len());
    for mut intent in found {
        if place.settleable(tx, &intent, shared_store, owners)? {
            release_in(tx, &intent.op_id)?;
        } else {
            if place.liveness(tx, &intent, shared_store, owners)? == Liveness::Uncertain {
                intent.uncertain = true;
            }
            live.push(intent);
        }
    }
    Ok(live)
}

/// The refusal a non-empty conflict set reports: an uncertain owner is
/// `Unresolved`, a live mount is `MountsActive`, any other live operation is
/// `Busy`.
pub(super) fn classify(found: &[GcIntent]) -> HistoryError {
    if let Some(dead) = found.iter().find(|intent| intent.uncertain) {
        return HistoryError::Unresolved(Box::new(conflict(dead)));
    }
    // A mount is a holder; an Init or a merge is another operation and is
    // `Busy` with its phase, never `MountsActive` (§5).
    let holders: Vec<GcHolder> = found
        .iter()
        .filter(|intent| intent.kind == GcIntentKind::Mount)
        .map(holder)
        .collect();
    if !holders.is_empty() {
        return HistoryError::MountsActive(Box::new(MountHolders::new(holders)));
    }
    match found.first() {
        Some(operation) => HistoryError::BusyOp(Box::new(conflict(operation))),
        None => HistoryError::Busy,
    }
}

pub(super) fn query(
    tx: &Transaction<'_>,
    key: &str,
    params: Vec<crate::backend::seam::Param>,
) -> HistoryResult<Vec<GcIntent>> {
    tx.query(key, params)?.iter().map(intent_row).collect()
}

/// The live intents `intent` conflicts with. A merge registers at project
/// scope, so mounts, Inits, removals and compactions in the project see it;
/// two merges conflict only when they name the same target Branch (#776 G3).
/// A merge into another Branch is left out before settling, so a dead one is
/// settled by the next mount, removal or compaction instead.
pub(super) fn conflicts_for(
    tx: &Transaction<'_>,
    intent: &GcIntent,
) -> HistoryResult<Vec<GcIntent>> {
    let mut found = scope_conflicts(tx, intent)?;
    prune_merges(intent, &mut found);
    Ok(found)
}

/// The conflict-set pruning every merge admission applies: a merge into
/// another Branch is not a conflict and is left to the next mount, removal or
/// compaction.  The failure-path sweep applies the same rule, so it judges the
/// rows the admission judged.
pub(super) fn prune_merges(intent: &GcIntent, found: &mut Vec<GcIntent>) {
    if intent.kind == GcIntentKind::Merge && intent.branch.is_some() {
        found.retain(|other| {
            other.kind != GcIntentKind::Merge
                || other.branch.is_none()
                || other.branch == intent.branch
        });
    }
}

/// The statement key and bound parameters of the admission's own conflict
/// scan.  The failure-path sweep is handed this pair, never a second
/// derivation from the intent (#814 §6.2 item 1).
pub(crate) fn conflict_pair(intent: &GcIntent) -> (&'static str, Vec<Param>) {
    let shared = intent.kind.shared();
    match intent.scope_kind {
        GcScopeKind::Store => (
            if shared { OPS_STORE } else { ALL_STORE },
            params![intent.op_id.to_vec()],
        ),
        GcScopeKind::Project => (
            if shared { OPS_PROJECT } else { ALL_PROJECT },
            params![
                intent.scope_id.clone(),
                intent.project.clone(),
                intent.op_id.to_vec()
            ],
        ),
        GcScopeKind::Branch => (
            if shared { OPS_BRANCH } else { ALL_BRANCH },
            params![
                intent.project_id.clone(),
                intent.scope_id.clone(),
                intent.op_id.to_vec()
            ],
        ),
    }
}

fn scope_conflicts(tx: &Transaction<'_>, intent: &GcIntent) -> HistoryResult<Vec<GcIntent>> {
    let (key, params) = conflict_pair(intent);
    query(tx, key, params)
}

/// The pre-admission scope check: the records an intent names must exist
/// before it can settle anything.
///
/// Project scope keeps the shipped rule (only a Mount requires the stack, so
/// `project.delete`'s retry on a retired stack still reaches `Retired`/
/// `Absent`).  Branch scope (#814 fix A) requires the filtered
/// `branch::branch` lookup *and* its live `layer_stack`, before
/// [`settle_dead`]: a missing or retired Branch is `Missing(Branch)` (the
/// filtered lookup also hides a Branch whose stack carries
/// `layer_stack_retired`), and a visible Branch whose stack row is absent is
/// `Missing(LayerStack)`.  This closes the writer-reachable detached-row race
/// (`branch.remove` reading the Branch, a concurrent `project.delete`
/// retiring the stack, then the registration landing after compaction removed
/// the Branch row).
pub(super) fn validate_scope(tx: &Transaction<'_>, intent: &GcIntent) -> HistoryResult<()> {
    match intent.scope_kind {
        GcScopeKind::Store => Ok(()),
        GcScopeKind::Project => {
            if intent.kind != GcIntentKind::Mount {
                return Ok(());
            }
            let stack = LayerStackId::from_slice(&intent.scope_id)
                .map_err(|_| HistoryError::InvalidInput("GC project scope"))?;
            if layerstack::layer_stack(tx, stack)?.is_none() {
                return Err(HistoryError::Missing(Missing::LayerStack));
            }
            Ok(())
        }
        GcScopeKind::Branch => {
            let branch = BranchId::from_slice(&intent.scope_id)
                .map_err(|_| HistoryError::InvalidInput("GC Branch scope"))?;
            let Some(record) = branch::branch(tx, branch)? else {
                return Err(HistoryError::Missing(Missing::Branch));
            };
            if layerstack::layer_stack(tx, record.stack)?.is_none() {
                return Err(HistoryError::Missing(Missing::LayerStack));
            }
            Ok(())
        }
    }
}

/// One registration inside the caller's write transaction.
///
/// `admit_ran` is the failure-path sweep's gate (#814 I5): it stays false
/// when [`validate_scope`] refuses, so a refusal that reached no admission
/// settles nothing; it turns true only after the validation passed and the
/// conflict scan/settle is about to run.
pub(crate) fn register_in(
    tx: &Transaction<'_>,
    intent: &GcIntent,
    postgres: bool,
    admit_ran: &mut bool,
) -> HistoryResult<()> {
    if !postgres && super::mount::try_sqlite_mount_insert(tx, intent)? {
        return Ok(());
    }
    validate_scope(tx, intent)?;
    *admit_ran = true;
    let owners = OwnerView::now();
    // The admitted call carries the current records it read, so admission
    // compares a conflicting intent's recorded place with those values.
    let mut place = PlaceView::for_intent(intent);
    let found = settle_dead(
        tx,
        conflicts_for(tx, intent)?,
        postgres,
        &owners,
        &mut place,
    )?;
    if !found.is_empty() {
        return Err(classify(&found));
    }
    let state = if intent.uncertain {
        "uncertain"
    } else {
        "live"
    };
    let uncertain = i64::from(intent.uncertain);
    let written = tx.execute(
        INSERT,
        params![
            intent.op_id.to_vec(),
            intent.kind.as_str(),
            intent.scope_kind.as_str(),
            intent.scope_id.clone(),
            intent.workspace.map(|bytes| hex(&bytes)),
            intent.sandbox.clone(),
            intent.machine.clone(),
            intent.project.clone(),
            intent.branch.clone(),
            intent.owner_runtime.clone(),
            intent.owner_boot.clone(),
            state,
            uncertain,
            intent.phase.clone(),
            place_evidence(intent),
            now_ms(),
        ],
    )?;
    (written > 0)
        .then_some(())
        .ok_or(HistoryError::Conflict("gc intent op released as done"))
}

/// The advisory keys a PostgreSQL intent names, Store key first, each with the
/// mode the registration takes it in.
///
/// The Store key is shared for every project- or Branch-scoped intent, even an
/// exclusive removal: `project.delete` must not exclude mounts of other
/// projects, and `branch.remove` excludes only its own Branch. Only a
/// Store-scoped exclusive intent (compaction) takes the Store key exclusively.
/// A Branch-scoped removal keeps the project key shared and takes only the
/// Branch key exclusively; a project-scoped one takes the project key
/// exclusively.
pub(crate) fn advisory_keys(catalog: CatalogId, intent: &GcIntent) -> Vec<(u8, Vec<u8>, bool)> {
    let scope_shared = intent.kind.shared();
    let store_shared = intent.scope_kind != GcScopeKind::Store || scope_shared;
    let mut keys = vec![(1u8, catalog.as_slice().to_vec(), store_shared)];
    match intent.scope_kind {
        GcScopeKind::Store => {}
        GcScopeKind::Project => keys.push((2, intent.scope_id.clone(), scope_shared)),
        GcScopeKind::Branch => {
            if let Some(project) = &intent.project_id {
                // A Branch-scope removal excludes the Branch, not the project.
                keys.push((2, project.clone(), true));
            }
            keys.push((3, intent.scope_id.clone(), scope_shared));
        }
    }
    // Design D's kind 5 (#848 §6.5), last, after the scope keys 1-3: every
    // registration that names a Sandbox takes the one name-only key shared,
    // so the sweep's exclusive take meets every named registration of that
    // name. The id is the Sandbox name alone (no machine, no generation):
    // a placed and a place-less registration of one name share it. No kind 4
    // exists in D, so the lock order is only scope keys then this one.
    if let Some(sandbox) = &intent.sandbox {
        keys.push((NAME_KIND, sandbox.as_bytes().to_vec(), true));
    }
    keys
}
/// The live intents recorded at `machine`, whatever their scope, in one read
/// transaction: the Store-side read the #848 sweep performs inside the
/// exclusive name key. Rows with no place are returned as read; the caller
/// classifies them (a named row with no generation is place-less).
pub(crate) fn machine_intents(
    provider: &HistoryProvider,
    machine: &str,
) -> HistoryResult<Vec<GcIntent>> {
    provider.read(|tx| query(tx, MACHINE_INTENTS, params![machine]))
}

/// The live intents of Sandbox `sandbox` at `machine` (design D's fresh read):
/// one snapshot, no pages, and the rows that do not name a machine too, so a
/// partial place is seen by the caller instead of silently omitted.
pub(crate) fn sandbox_intents(
    provider: &HistoryProvider,
    machine: &str,
    sandbox: &str,
) -> HistoryResult<Vec<GcIntent>> {
    provider.read(|tx| query(tx, SANDBOX_INTENTS, params![sandbox, machine]))
}

/// The Store-wide GC advisory key of `catalog`: compaction takes it
/// exclusively, every mount and other intent shared, so a transaction-level
/// exclusive take succeeds only while no GC op uses the Store (#804 §5.2).
pub(crate) fn store_advisory_key(catalog: CatalogId) -> i64 {
    let id = catalog.as_slice().to_vec();
    advisory_key(catalog, 1, &id)
}
pub(super) fn advisory_key(catalog: CatalogId, kind: u8, id: &[u8]) -> i64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layerfs/advisory/v1\0");
    hasher.update(catalog.as_slice());
    hasher.update(&[kind]);
    hasher.update(id);
    let digest = hasher.finalize();
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest.as_bytes()[..8]);
    i64::from_be_bytes(head)
}
const EMPTY_OP: [u8; 16] = [0u8; 16];
fn xact_lock(tx: &Transaction<'_>, key: i64, shared: bool) -> HistoryResult<()> {
    let found = tx.query(
        if shared {
            LOCK_XACT_SHARED
        } else {
            LOCK_XACT_EXCLUSIVE
        },
        params![key],
    )?;
    if found.is_empty() {
        return Err(if shared {
            HistoryError::MountsActive(Box::new(MountHolders::new(Vec::new())))
        } else {
            HistoryError::Busy
        });
    }
    Ok(())
}

/// The intents one advisory-key scope names, in the vocabulary the shared
/// lock failure needs to report a holder.
pub(super) fn scope_intents(
    tx: &Transaction<'_>,
    kind: u8,
    id: &[u8],
) -> HistoryResult<Vec<GcIntent>> {
    match kind {
        1 => query(tx, ALL_STORE, params![EMPTY_OP.to_vec()]),
        2 => query(
            tx,
            ALL_PROJECT,
            params![id.to_vec(), Option::<String>::None, EMPTY_OP.to_vec()],
        ),
        3 => query(
            tx,
            ALL_BRANCH,
            params![Option::<Vec<u8>>::None, id.to_vec(), EMPTY_OP.to_vec()],
        ),
        _ => Ok(Vec::new()),
    }
}

/// One live advisory-key holder as `pg_locks`/`pg_stat_activity` report it:
/// pid, `client_addr` and `backend_start`.
type AdvisoryHolder = (i64, Option<String>, Option<String>);

/// The live session holding one advisory key.
pub(super) fn advisory_holder(
    tx: &Transaction<'_>,
    key: i64,
) -> HistoryResult<Option<AdvisoryHolder>> {
    // PostgreSQL-only text: `statement()` resolves it through the PG set.
    let rows = tx.query("gc_advisory_holder", params![key])?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    Ok(Some((
        row.get::<i64>(0)?,
        row.get::<Option<String>>(1)?,
        row.get::<Option<String>>(2)?,
    )))
}

/// The refusal a named lock reports: the live intents at that scope (a mount
/// is `MountsActive`, any other operation `Busy` with `{entity,phase,op}`),
/// or, when no row exists, the backend the server names.
fn lock_refusal(
    tx: &Transaction<'_>,
    kind: u8,
    id: &[u8],
    key: i64,
) -> HistoryResult<HistoryError> {
    let found = scope_intents(tx, kind, id)?;
    if !found.is_empty() {
        return Ok(classify(&found));
    }
    let scope = match kind {
        2 => GcScopeKind::Project,
        3 => GcScopeKind::Branch,
        _ => GcScopeKind::Store,
    };
    let mut conflict = OpConflict::new(
        if kind == 1 {
            GcIntentKind::Compaction
        } else {
            GcIntentKind::Removal
        },
        scope,
        if kind == 1 {
            "store".to_owned()
        } else {
            hex(id)
        },
        None,
        String::new(),
        false,
    );
    if let Some((pid, client_addr, backend_start)) = advisory_holder(tx, key)? {
        conflict = conflict.with_backend(Some(pid), client_addr, backend_start);
    }
    Ok(HistoryError::BusyOp(Box::new(conflict)))
}

/// PostgreSQL: the Store key a removal shares with every mount, taken first.
pub(super) fn lock_store_shared(tx: &Transaction<'_>, catalog: CatalogId) -> HistoryResult<()> {
    let key = advisory_key(catalog, 1, catalog.as_slice());
    match xact_lock(tx, key, true) {
        Ok(()) => Ok(()),
        Err(_) => Err(lock_refusal(tx, 1, catalog.as_slice(), key)?),
    }
}

/// PostgreSQL: one project or Branch key.
pub(super) fn lock_scope(
    tx: &Transaction<'_>,
    catalog: CatalogId,
    kind: u8,
    id: &[u8],
    shared: bool,
) -> HistoryResult<()> {
    let key = advisory_key(catalog, kind, id);
    match xact_lock(tx, key, shared) {
        Ok(()) => Ok(()),
        Err(_) => Err(lock_refusal(tx, kind, id, key)?),
    }
}

/// PostgreSQL: take the project epoch row a removal marker transaction will
/// bump, `FOR UPDATE`, as the first statement that reads it in that
/// transaction.
///
/// `FOR SHARE` here and `UPDATE ... epoch = epoch + 1` later was a classic
/// lock upgrade: two removals in one project both held the shared row lock and
/// then both waited to upgrade it, so PostgreSQL aborted one with `40P01`
/// (deadlock). The exclusive lock orders them on the row: the loser waits for
/// the winner's commit, then reads (and bumps) the value the winner wrote.
/// SQLite's single `BEGIN IMMEDIATE` writer already excludes another marker
/// transaction, so there the statement only proves the row exists.
pub(super) fn epoch_hold(
    tx: &Transaction<'_>,
    postgres: bool,
    stack: LayerStackId,
) -> HistoryResult<()> {
    if !postgres {
        return Ok(());
    }
    let found = tx.query(EPOCH_LOCK, [stack.as_slice()])?;
    if found.len() != 1 {
        return Err(HistoryError::Conflict("project epoch"));
    }
    Ok(())
}

pub(super) fn release_in(tx: &Transaction<'_>, op_id: &[u8; 16]) -> HistoryResult<()> {
    tx.execute(RELEASE, [op_id.as_slice()])?;
    Ok(())
}

/// Marks one live intent uncertain; `false` when no live or uncertain row
/// has the op (none, or one already retained `done`, which stays as it is).
fn uncertain_in(tx: &Transaction<'_>, op_id: &[u8; 16]) -> HistoryResult<bool> {
    Ok(tx.execute(UNCERTAIN, params![now_ms(), op_id.as_slice()])? > 0)
}

/// Marks one intent uncertain; its owner should settle it later. `false`
/// when the op has no live or uncertain row.
pub(crate) fn mark_uncertain(provider: &HistoryProvider, op_id: &[u8; 16]) -> HistoryResult<bool> {
    provider.write(|tx| uncertain_in(tx, op_id))
}
/// The exclusive Store key a compaction takes before it settles a leftover
/// op, so two compactions can never settle the same `gc_op` at once. The
/// registration that follows takes its own key level; dropping the claim
/// leaves that one held for `gc_release`. On SQLite this is a no-op: the lane
/// and the single write transaction are the exclusion.
pub(crate) struct StoreClaim<'a> {
    provider: &'a HistoryProvider,
    /// The key level the claim holds, until it is unlocked, and the epoch
    /// of the connection holding it.
    held: Vec<crate::backend::postgresql::session::connection::SessionKey>,
    epoch: u64,
}
impl HistoryProvider {
    /// Takes this Store's exclusive advisory key without registering an intent
    /// row, so a compaction can settle a leftover op under the key.
    pub(crate) fn claim_store_exclusive(&self) -> HistoryResult<StoreClaim<'_>> {
        let (held, epoch) = match &self.engine {
            Engine::Postgres(session) => {
                let keys = [(1u8, self.catalog_id.as_slice().to_vec(), false)];
                session_lock(session, self.catalog_id, &keys)?
            }
            Engine::Sqlite(_) => (Vec::new(), 0),
        };
        Ok(StoreClaim {
            provider: self,
            held,
            epoch,
        })
    }
}
impl StoreClaim<'_> {
    /// Releases the claim's one key level, leaving the level a registration
    /// took in the meantime held.
    fn unlock(&mut self) {
        let held = std::mem::take(&mut self.held);
        if let Engine::Postgres(session) = &self.provider.engine {
            let _ = session_unlock(session, &held, Some(self.epoch));
        }
    }
}
impl Drop for StoreClaim<'_> {
    fn drop(&mut self) {
        self.unlock();
    }
}
impl HistoryProvider {
    /// Whether `pid` holds this Store's exclusive advisory key, as `pg_locks`
    /// reports it: the §8 lost-`COMMIT` guard. A recorded owner that still
    /// holds the key is a live compaction, so the next call reports `Busy` and
    /// never terminates it; one that does not hold it is a lost reply, which
    /// the recovery may terminate.
    pub(crate) fn store_key_held_by(&self, pid: i64) -> HistoryResult<bool> {
        let Engine::Postgres(session) = &self.engine else {
            return Ok(false);
        };
        let key = advisory_key(self.catalog_id, 1, self.catalog_id.as_slice());
        session.run(false, |tx| {
            let rows = tx.query(
                "SELECT (count(*) > 0)::int FROM pg_locks l \
                  WHERE l.locktype='advisory' AND l.granted AND l.objsubid=1 \
                    AND l.classid::bigint = (($1::bigint >> 32) & 4294967295) \
                    AND l.objid::bigint = ($1::bigint & 4294967295) \
                    AND l.pid=$2",
                vec![Param::I64(key), Param::I64(pid)],
            )?;
            let held = rows
                .first()
                .map(|row| row.get::<i64>(0))
                .transpose()?
                .unwrap_or(0);
            Ok(held != 0)
        })
    }
}

/// One bounded page of retained `done` audit rows, oldest first. The live
/// admission queries filter `state <> 'done'`; this read is the only one that
/// sees them, and it never changes a row.
pub(crate) fn done_intents(
    provider: &HistoryProvider,
    page: u32,
    limit: u32,
) -> HistoryResult<GcAuditPage> {
    let limit = limit.clamp(1, MAXIMUM_AUDIT_PAGE);
    let offset = i64::from(page) * i64::from(limit);
    provider.read(|tx| {
        let rows = tx.query(DONE, params![i64::from(limit), offset])?;
        let items = rows
            .iter()
            .map(done_row)
            .collect::<HistoryResult<Vec<GcIntentDone>>>()?;
        let has_more = items.len() as u64 == u64::from(limit);
        Ok(GcAuditPage {
            items,
            page,
            limit,
            has_more,
        })
    })
}

/// One bounded keyset page of the retained `done` rows of one Branch,
/// oldest first by `(updated_ms, op_id)`: the rows strictly after `after`.
/// It reads one row more than `limit` to know whether a page follows, so no
/// second read can disagree with the first. The operator audit is scoped to
/// the Branch it names. Paging never repeats a row, and never skips a row
/// of the Branch identity it was retained under; a row of a Branch created
/// again under the same names can sort below rows of the earlier identity
/// (the guarantee is spelled out in `gc_intent_done_branch.sql`).
pub(crate) fn done_intents_branch(
    provider: &HistoryProvider,
    project: &str,
    branch: &str,
    after: Option<GcAuditAfter>,
    limit: u32,
) -> HistoryResult<GcBranchAuditPage> {
    let limit = limit.clamp(1, MAXIMUM_AUDIT_PAGE);
    // the first page starts before every row: the smallest time, and an
    // empty op that every 16-byte op follows
    let (since, op) = after.map_or((i64::MIN, Vec::new()), |after| {
        (after.updated_ms, after.op_id.to_vec())
    });
    provider.read(|tx| {
        let rows = tx.query(
            DONE_BRANCH,
            params![project, branch, since, op, i64::from(limit) + 1],
        )?;
        let mut items = rows
            .iter()
            .map(done_row)
            .collect::<HistoryResult<Vec<GcIntentDone>>>()?;
        let more = items.len() > limit as usize;
        items.truncate(limit as usize);
        let next = (items.last()).filter(|_| more).map(|last| GcAuditAfter {
            updated_ms: last.updated_ms,
            op_id: last.op_id,
        });
        Ok(GcBranchAuditPage { items, limit, next })
    })
}
