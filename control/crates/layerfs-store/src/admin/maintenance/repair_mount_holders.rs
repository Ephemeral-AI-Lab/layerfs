//! `store.repair_mount_holders` where the Store's calls run: in this process
//! for a PostgreSQL Store or a SQLite Store on this computer, or in the
//! machine's worker (`store.repair`) for a SQLite Store there. The caller's
//! side resolves the project and the cursor ([`Repair`] is what crosses);
//! this side reads the Branch's mount intents and the Init, merge and
//! removal intents at the Branch and its project, judges each with the same
//! owner check and place view admission uses, and acts on one explicit op.
//! An operation row records no place, so only its owner can prove it gone:
//! one left by an owner in another PID namespace or on another host would
//! otherwise hold its scopes until the owner's boot ends (#776 G1).
//!
//! `list` and `preview` write nothing: one page of holders by op, each with
//! its row `status` (`live`, `uncertain`) and the `liveness` admission would
//! give it now. Drop removes one rechecked label. Audit reads only
//! historical releases. Neither operation writes an intermediate state.
use crate::admin::open::args::OpenArgs;
use crate::admin::open::service::with_service;
use crate::data::branch::branch_named;
use crate::Result;
use layerfs_history::{
    BranchId, GcAuditAfter, GcIntent, GcIntentKind, GcScopeKind, HistoryCatalog, Liveness,
    MountHolderView,
};
use layerfs_home::reply::outcome::{busy, conflict, failed, invalid_input, not_found};
use layerfs_protocol::sdk::SdkValue;
use layerfs_protocol::sdk::{hex, unhex};
use layerfs_store_service::history::gc_admission;

/// The actions the call takes.
pub const ACTIONS: [&str; 4] = ["list", "preview", "drop", "audit"];

pub(crate) fn validate(request: &Repair) -> Result<()> {
    if !ACTIONS.contains(&request.action.as_str()) {
        return Err(invalid_input("use list, preview, audit or drop. Instead of settle and release, use drop --op ID --expect-dead for one proven-dead holder"));
    }
    if request.action == "drop" {
        if request.expect_dead == request.force
            || request.legacy
            || !request.operator.is_empty()
            || request.op.is_none()
        {
            return Err(invalid_input("drop needs --op and exactly one of --expect-dead or --force, without --legacy or --operator"));
        }
    } else if request.expect_dead || request.force {
        return Err(invalid_input(
            "--expect-dead and --force apply only to drop",
        ));
    }
    Ok(())
}

/// One repair as the side that holds the Store runs it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Repair {
    /// The project's name in its Store.
    pub project: String,
    /// The Branch whose holders it repairs.
    pub branch: String,
    /// One of [`ACTIONS`].
    pub action: String,
    /// Exact holder to drop.
    pub op: Option<[u8; 16]>,
    /// Legacy wire field, rejected on drop.
    pub legacy: bool,
    /// The operator verified abandonment after draining old writers.
    pub force: bool,
    /// Recheck that the holder is dead before dropping it.
    pub expect_dead: bool,
    /// Historical audit option, rejected on drop.
    pub operator: String,
    /// Where the page starts, from the caller's cursor: the last holder op
    /// listed (`list`, `preview`) or the last audit row's
    /// `<updated_ms>:<op>` (`audit`).
    pub after: Option<SdkValue>,
    /// The rows of one page.
    pub limit: u32,
}

impl Repair {
    /// The request as a worker frame's fields.
    #[must_use]
    pub fn to_fields(&self) -> Vec<(String, SdkValue)> {
        let text = |value: &str| SdkValue::text(value);
        vec![
            ("project".to_owned(), text(&self.project)),
            ("branch".to_owned(), text(&self.branch)),
            ("action".to_owned(), text(&self.action)),
            (
                "op".to_owned(),
                SdkValue::opt_text(self.op.map(|op| hex(&op))),
            ),
            ("legacy".to_owned(), SdkValue::Bool(self.legacy)),
            ("force".to_owned(), SdkValue::Bool(self.force)),
            ("expect_dead".to_owned(), SdkValue::Bool(self.expect_dead)),
            ("operator".to_owned(), text(&self.operator)),
            ("after".to_owned(), self.after.clone().unwrap_or_default()),
            ("limit".to_owned(), SdkValue::Int(i64::from(self.limit))),
        ]
    }

    /// The request a worker frame's `args` carry; a missing name or a
    /// malformed op is `InvalidInput`.
    pub fn read(args: &SdkValue) -> Result<Self> {
        let named = |name: &str| {
            args.get_text(name)
                .map(str::to_owned)
                .ok_or_else(|| invalid_input(format!("a Store repair names its {name}")))
        };
        Ok(Self {
            project: named("project")?,
            branch: named("branch")?,
            action: named("action")?,
            op: op_of(args.get_text("op"))?,
            legacy: args.get_bool("legacy"),
            force: args.get_bool("force"),
            expect_dead: args.get_bool("expect_dead"),
            operator: args.get_text("operator").unwrap_or("").to_owned(),
            after: args.get("after").filter(|v| **v != SdkValue::Null).cloned(),
            limit: (args.get_int("limit"))
                .and_then(|limit| u32::try_from(limit).ok())
                .unwrap_or(100),
        })
    }
}

/// A holder op as given: 16 bytes of hex, or none.
pub fn op_of(text: Option<&str>) -> Result<Option<[u8; 16]>> {
    match text {
        None | Some("") => Ok(None),
        Some(text) => unhex(text)
            .and_then(|bytes| bytes.try_into().ok())
            .map(Some)
            .ok_or_else(|| invalid_input("op must be 16 bytes of hex")),
    }
}

/// Validate again at the executing side, including calls from an older client.
pub fn repair_at(open: &OpenArgs, request: &Repair) -> Result<SdkValue> {
    validate(request)?;
    if request.action == "audit" {
        return audit(open, request);
    }
    let branch = branch_named(open, &request.project, &request.branch)?;
    crate::admin::route::place_view::scoped(open, || {
        with_service(open, |service| {
            holders(service.store.history(), branch, request)
        })
    })
}

/// One keyset page of the Branch's retained `done` rows, oldest first by
/// `(updated_ms, op)`; the last row's place travels in the cursor, so a
/// release between two pages repeats no row and skips none of the Branch's
/// own; only a row of a Branch created again under the same names can sort
/// below rows already paged (see `GcAuditAfter`).
fn audit(open: &OpenArgs, request: &Repair) -> Result<SdkValue> {
    let after = audit_after(request.after.as_ref())?;
    with_service(open, |service| {
        let read = gc_admission::done_intents_branch(
            service.store.history(),
            &request.project,
            &request.branch,
            after,
            request.limit,
        )
        .map_err(failed)?;
        let items = read.items.iter().map(gc_admission::done_value).collect();
        let next = read.next.map_or(SdkValue::Null, |next| {
            SdkValue::text(format!("{}:{}", next.updated_ms, hex(&next.op_id)))
        });
        Ok(SdkValue::map([
            ("action", SdkValue::text("audit")),
            ("items", SdkValue::List(items)),
            ("next", next),
        ]))
    })
}

/// The audit page's start as the cursor carries it, `<updated_ms>:<op>`;
/// anything else is `InvalidInput`, as a malformed holder op is.
fn audit_after(after: Option<&SdkValue>) -> Result<Option<GcAuditAfter>> {
    let Some(after) = after else {
        return Ok(None);
    };
    let malformed = || invalid_input("the audit cursor is malformed");
    let SdkValue::Text(text) = after else {
        return Err(malformed());
    };
    let (updated_ms, op) = text.split_once(':').ok_or_else(malformed)?;
    let updated_ms = updated_ms.parse::<i64>().map_err(|_| malformed())?;
    let op_id = unhex(op)
        .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
        .ok_or_else(malformed)?;
    Ok(Some(GcAuditAfter { updated_ms, op_id }))
}

/// A bounded Store-wide mount preview for the PostgreSQL doctor. Use the
/// same liveness and row formatting as the operator's Branch preview.
pub fn preview_mounts(
    store: &layerfs_persistence::PostgresHandles,
    limit: u32,
) -> Result<SdkValue> {
    let mounts = store
        .mount_intents(limit.saturating_add(1))
        .map_err(failed)?;
    page(&store.history, &mounts, "preview", limit, None)
}

fn intents(catalog: &dyn HistoryCatalog, branch: BranchId) -> Result<Vec<GcIntent>> {
    let operation = |intent: &GcIntent| {
        matches!(
            intent.kind,
            GcIntentKind::Init | GcIntentKind::Merge | GcIntentKind::Removal
        )
    };
    let mut mounts: Vec<GcIntent> = (catalog.gc_intents(GcScopeKind::Branch, branch.as_slice()))
        .map_err(failed)?
        .into_iter()
        .filter(|intent| intent.kind == GcIntentKind::Mount || operation(intent))
        .collect();
    if let Some(record) = catalog.branch(branch).map_err(failed)? {
        let project = catalog.gc_intents(GcScopeKind::Project, record.stack.as_slice());
        mounts.extend(project.map_err(failed)?.into_iter().filter(operation));
    }
    mounts.sort_by_key(|intent| intent.op_id);
    mounts.dedup_by_key(|intent| intent.op_id);
    Ok(mounts)
}

fn holders(catalog: &dyn HistoryCatalog, branch: BranchId, request: &Repair) -> Result<SdkValue> {
    let mounts = intents(catalog, branch)?;
    let Repair { limit, after, .. } = request;
    let action = request.action.as_str();
    if matches!(action, "list" | "preview") {
        return page(catalog, &mounts, action, *limit, after.as_ref());
    }
    let op = request
        .op
        .ok_or_else(|| invalid_input(format!("{action} needs the holder op")))?;
    let shown = hex(&op);
    let index = mounts
        .binary_search_by_key(&op, |intent| intent.op_id)
        .map_err(|_| not_found(format!("no holder {shown} at this Branch or its project")))?;
    let found = &mounts[index];
    match catalog.gc_drop_holder(found, request.force) {
        Ok(true) => {}
        Ok(false) => return Err(not_found(format!("holder {shown} was already released"))),
        Err(error) => {
            return Err(match error.cause() {
                layerfs_history::HistoryError::Conflict(reason) => {
                    conflict(format!("{shown}: {reason}"))
                }
                layerfs_history::HistoryError::Busy => {
                    busy(format!("holder {shown} is still protected"))
                }
                _ => layerfs_store_service::lookup::history_in(
                    error,
                    found.scope_kind,
                    if found.scope_kind == GcScopeKind::Project {
                        &request.project
                    } else {
                        &request.branch
                    },
                    None,
                    Some(&op),
                ),
            })
        }
    }
    Ok(SdkValue::map([
        ("action", SdkValue::text(action)),
        ("operation", SdkValue::text(shown)),
        ("status", SdkValue::text("released")),
    ]))
}

/// One page of holders after the cursor's op, each judged now.
fn page(
    catalog: &dyn HistoryCatalog,
    mounts: &[GcIntent],
    action: &str,
    limit: u32,
    after: Option<&SdkValue>,
) -> Result<SdkValue> {
    // intents() returns distinct rows in op order. Keep the page borrowed.
    let start = match after {
        Some(SdkValue::Text(text)) => {
            op_of(Some(text))?.map_or(0, |op| mounts.partition_point(|intent| intent.op_id <= op))
        }
        _ => 0,
    };
    let remaining = &mounts[start..];
    let shown = &remaining[..remaining.len().min(limit as usize)];
    let next = match shown.last() {
        Some(last) if shown.len() < remaining.len() => SdkValue::text(hex(&last.op_id)),
        _ => SdkValue::Null,
    };
    let judged = gc_admission::liveness(catalog, shown).map_err(failed)?;
    let items = (shown.iter().zip(judged))
        .map(|(intent, liveness)| holder_row(intent, liveness))
        .collect();
    Ok(SdkValue::map([
        ("action", SdkValue::text(action)),
        ("items", SdkValue::List(items)),
        ("next", next),
    ]))
}

/// The word a [`Liveness`] is shown as.
#[must_use]
pub fn liveness_word(liveness: Liveness) -> &'static str {
    match liveness {
        Liveness::Live => "live",
        Liveness::Uncertain => "uncertain",
        Liveness::Dead => "dead",
    }
}

/// The safe flag means the owner is currently proven dead.
fn holder_row(intent: &GcIntent, liveness: Liveness) -> SdkValue {
    let holder = MountHolderView::of(intent);
    let status = holder.state();
    let legacy = intent.kind == GcIntentKind::Mount && holder.legacy();
    let text = SdkValue::opt_text;
    let workspace = holder.workspace.map(|ws| hex(&ws));
    SdkValue::map([
        ("operation", SdkValue::text(hex(&holder.op))),
        ("kind", SdkValue::text(intent.kind.as_str())),
        ("branch", text(holder.branch)),
        ("project", text(holder.project)),
        ("workspace", text(workspace)),
        ("sandbox", text(holder.sandbox)),
        ("machine", text(holder.machine)),
        ("owner_runtime", text(holder.owner_runtime)),
        ("owner_boot", text(holder.owner_boot)),
        ("machine_incarnation", text(holder.machine_incarnation)),
        ("sandbox_generation", text(holder.sandbox_generation)),
        ("status", SdkValue::text(status)),
        ("liveness", SdkValue::text(liveness_word(liveness))),
        ("safe", SdkValue::Bool(liveness == Liveness::Dead)),
        ("legacy", SdkValue::Bool(legacy)),
    ])
}
