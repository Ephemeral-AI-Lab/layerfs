//! `store.mount_holders` (Ephemeral-AI-Lab/layerfs#748; moved from
//! `store/mount_holders.rs`): the Store's live mount admissions, at most
//! 64, each judged by the rule `store repair-mount-holders … preview`
//! answers (`layerfs_store::admin::with_users::repair`, the same
//! `liveness` admission gives: `live`, `uncertain`, `dead`). The doctor
//! adds no second rule.
//!
//! A holder is this home's when its row names a Sandbox this home records
//! or recorded (its current record or its retired tombstone: the place view
//! admission judges with, `place_view::from_home`); only those can be
//! orphans. One whose liveness is not `live` is an error: nothing of this
//! home can prove it is live, and it keeps the Branch from removal and the
//! Store from compaction. Holders proved dead can be settled then released.
//! Uncertain holders may still be active and have no executable remedy. On a
//! shared Store admission keeps a holder uncertain even when this home's
//! records say its Sandbox ended (another copy of the home may run it); the
//! message then names the operator's repair. Holders of another home
//! on a shared Store are a notice; a healthy Workspace's holder (`live`) is
//! never reported. Past 64 rows the check is `not_checked, incomplete`.
//!
//! Rows: a sqlite Store's come from its shallow cut, read where its file is
//! (the whole Store, one bounded read), and only this home's holders are
//! previewed, once per Branch. A PostgreSQL Store has no Store-wide read,
//! so its projects' Branches are previewed one by one on one open service
//! (`repair_mount_holders::repair_at`, the call's own Store side), until
//! 64 holders or the budget's end. The doctor changes no row.
use super::MOUNT_HOLDERS;
use crate::doctor::probe::Probe;
use crate::doctor::remedy::{Remedy, Safety, Step};
use crate::doctor::verdict::{Reason, Status, Verdict};
use layerfs_history::{HistoryCatalog, Liveness, PlaceAuthority, PlaceView};
use layerfs_home::reply::outcome::shell_word;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::maintenance::repair_mount_holders::preview_catalog;
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::admin::route::place_view;
use layerfs_store::admin::with_users::{repair, RepairRequest};
use std::collections::{BTreeMap, BTreeSet};

/// The most holders one probe judges.
pub const LIMIT: usize = 64;
/// The remedy's id in `PROOFS`.
pub const REMEDY: &str = "store.mount_holders.settle_release";
/// The call its steps make.
pub const CALL: &str = "store.repair_mount_holders";
/// Holders named in the evidence; the rest are counted.
const SHOWN: usize = 8;
/// The rows of one preview page.
const PAGE: u32 = 100;

/// One holder: its row, whether this home owns it, whether this home's
/// records alone say its place ended, its liveness once judged.
struct Holder {
    row: SdkValue,
    owned: bool,
    ended: bool,
    liveness: Option<String>,
}

/// The holders of sqlite Store `record`, `rows` as its shallow cut read
/// them (a list, or `{ error }`).
pub(super) fn sqlite(probe: &Probe<'_>, record: &StoreRecord, rows: Option<&SdkValue>) -> Verdict {
    let rows = match rows {
        Some(SdkValue::List(rows)) => rows,
        other => {
            let why = (other.and_then(|value| value.get_text("error")))
                .unwrap_or("the shallow cut did not report them");
            return unjudged(
                Reason::Lost,
                format!("its mount holders cannot be read: {why}"),
            );
        }
    };
    if rows.len() > LIMIT {
        return incomplete();
    }
    let view = place_view::from_home(probe.home).unwrap_or_default();
    let mut holders: Vec<Holder> = (rows.iter())
        .map(|row| Holder {
            owned: owns(&view, row),
            // admission on a sqlite Store judges by these records itself
            ended: false,
            liveness: None,
            row: row.clone(),
        })
        .collect();
    let branches: BTreeSet<(String, String)> = (holders.iter())
        .filter(|holder| holder.owned)
        .filter_map(|holder| names(&holder.row))
        .collect();
    let mut judged = BTreeMap::new();
    for (project, branch) in branches {
        if probe.expired() {
            return unjudged(
                Reason::Timeout,
                "its mount holders were not all judged in time",
            );
        }
        let request = RepairRequest {
            project: format!("{}/{project}", record.name()),
            branch,
            action: "preview".to_owned(),
            limit: Some(i64::from(PAGE)),
            ..RepairRequest::default()
        };
        match repair(probe.home, &request) {
            Ok(page) => judged.extend(items(&page).iter().filter_map(|row| {
                Some((
                    row.get_text("operation")?.to_owned(),
                    row.get_text("liveness")?.to_owned(),
                ))
            })),
            Err(refusal) => return refused(&refusal),
        }
    }
    for holder in &mut holders {
        if let Some(op) = holder.row.get_text("operation") {
            holder.liveness = judged.get(op).cloned();
        }
    }
    judge(record.name(), &holders)
}

/// The holders of PostgreSQL Store `record`: every Branch of its listed
/// projects previewed on one open service.
pub(super) fn postgresql(probe: &Probe<'_>, record: &StoreRecord) -> Verdict {
    let open = match OpenArgs::of_record(probe.home, record.name(), record) {
        Ok(open) => open,
        Err(refusal) => return refused(&refusal),
    };
    let catalog = match layerfs_store::backend::postgresql::diagnostic::catalog_before(
        record,
        probe.deadline,
    ) {
        Ok(handles) => handles.history,
        Err(_) if probe.expired() => {
            return unjudged(
                Reason::Timeout,
                "its mount holders were not all read in time",
            )
        }
        Err(refusal) => return refused(&refusal),
    };
    let rows = match place_view::scoped(&open, || walk(probe, &catalog)) {
        Ok(Walked::All(rows)) => rows,
        Ok(Walked::Incomplete) => return incomplete(),
        Ok(Walked::Truncated) => {
            return unjudged(
                Reason::Incomplete,
                "a Branch preview has unread intent rows",
            )
        }
        Ok(Walked::Stopped(reason)) => {
            return unjudged(reason, "the mount-holder read stopped before finishing")
        }
        Err(_) if probe.expired() => {
            return unjudged(
                Reason::Timeout,
                "its mount holders were not all read in time",
            )
        }
        Err(refusal) => return refused(&refusal),
    };
    let view = place_view::from_home(probe.home).unwrap_or_default();
    let holders: Vec<Holder> = (rows.into_iter())
        .map(|row| Holder {
            owned: owns(&view, &row),
            ended: ended(&view, &row),
            liveness: row.get_text("liveness").map(str::to_owned),
            row,
        })
        .collect();
    judge(record.name(), &holders)
}

/// How a walk of a PostgreSQL Store's Branches ended.
enum Walked {
    /// Every Branch read: its mount holders, judged.
    All(Vec<SdkValue>),
    /// More than [`LIMIT`] holders.
    Incomplete,
    /// A Branch preview has more pages than were inspected.
    Truncated,
    /// The walk was cancelled or its budget ended first.
    Stopped(Reason),
}

fn walk(probe: &Probe<'_>, catalog: &dyn HistoryCatalog) -> Result<Walked, SdkRefusal> {
    use layerfs_home::reply::outcome::failed;
    let projects = layerfs_project::store::projects(catalog).map_err(failed)?;
    let mut rows = Vec::new();
    for project in projects {
        let mut after: Option<String> = None;
        loop {
            if let Some(reason) = stopped(probe) {
                return Ok(Walked::Stopped(reason));
            }
            let branches = catalog
                .branches_from(
                    project.id,
                    after.as_deref().unwrap_or(""),
                    after.is_none(),
                    PAGE as u16,
                )
                .map_err(failed)?;
            for branch in &branches {
                if let Some(reason) = stopped(probe) {
                    return Ok(Walked::Stopped(reason));
                }
                let preview = preview_catalog(catalog, branch.id, PAGE)?;
                let mounts = items(&preview)
                    .iter()
                    .filter(|row| row.get_text("kind") == Some("mount"));
                rows.extend(mounts.cloned());
                if preview.get_text("next").is_some() {
                    return Ok(Walked::Truncated);
                }
                if rows.len() > LIMIT {
                    return Ok(Walked::Incomplete);
                }
            }
            if branches.len() < PAGE as usize {
                break;
            }
            after = branches
                .last()
                .map(|branch| branch.name.as_str().to_owned());
        }
    }
    Ok(Walked::All(rows))
}

fn stopped(probe: &Probe<'_>) -> Option<Reason> {
    if probe.cancelled() {
        return Some(Reason::Cancelled);
    }
    probe.expired().then_some(Reason::Timeout)
}

/// The holders' verdict: an error for this home's holders that are not
/// `live`, with their remedy when every one names its project and Branch
/// (the operator's repair when only this home's records say they ended);
/// a notice for another home's; `not_checked` for this home's holders no
/// preview judged; else `ok`.
fn judge(store: &str, holders: &[Holder]) -> Verdict {
    let orphans: Vec<&Holder> = (holders.iter())
        .filter(|h| h.owned && h.liveness.as_deref().is_some_and(|l| l != "live"))
        .collect();
    let unproven: Vec<&Holder> = (orphans.iter().copied())
        .filter(|holder| holder.liveness.as_deref() != Some("dead"))
        .collect();
    if let Some(first) = unproven.iter().find(|holder| !holder.ended) {
        let message = format!(
            "mount holder {} of Sandbox {} on {} may still be active",
            hint(&first.row, "operation"),
            hint(&first.row, "sandbox"),
            hint(&first.row, "machine"),
        );
        return Verdict::found(Status::Error, MOUNT_HOLDERS, message)
            .evidence(evidence(&orphans))
            .no_fix("the holder's custody is uncertain; releasing it may remove protection from a live Workspace");
    }
    if let Some(first) = unproven.first() {
        let row = &first.row;
        let message = format!(
            "{} mount holder(s) left on the shared Store by Sandboxes this home's records say ended, holder {} of Sandbox {} on {} first: they keep their Branches from removal and the Store from compaction",
            unproven.len(),
            hint(row, "operation"),
            hint(row, "sandbox"),
            hint(row, "machine"),
        );
        let message = match repair_by_hand(store, first) {
            Some(repair) => format!("{message}; {repair}"),
            None => message,
        };
        return Verdict::found(Status::Error, MOUNT_HOLDERS, message)
            .evidence(evidence(&orphans))
            .no_fix("only this home's records say the Sandbox ended, and another copy of this home may still run it, so nothing proves the holder dead");
    }
    if let Some(first) = orphans.first() {
        let row = &first.row;
        let message = match orphans.len() {
            1 => format!(
                "mount holder {} of Sandbox {} on {} (project {}, Branch {}) is {}: no Sandbox of this home holds it, and it keeps the Branch from removal and the Store from compaction",
                hint(row, "operation"),
                hint(row, "sandbox"),
                hint(row, "machine"),
                hint(row, "project"),
                hint(row, "branch"),
                first.liveness.as_deref().unwrap_or("unknown"),
            ),
            n => format!(
                "{n} mount holders of Sandboxes this home recorded are not live, Sandbox {} first: they keep their Branches from removal and the Store from compaction",
                hint(row, "sandbox")
            ),
        };
        return Verdict::found(Status::Error, MOUNT_HOLDERS, message)
            .evidence(evidence(&orphans))
            .remedy(
                remedy(store, &orphans),
                "a holder names no project or Branch, so the repair cannot be named for it",
            );
    }
    let unjudged = (holders.iter())
        .filter(|h| h.owned && h.liveness.is_none())
        .count();
    if unjudged > 0 {
        return unjudged_verdict(unjudged);
    }
    let foreign: Vec<&Holder> = holders.iter().filter(|h| !h.owned).collect();
    match foreign.first() {
        None => Verdict::ok(),
        Some(first) => {
            let message = format!(
                "{} mount holder(s) of Sandboxes this home does not record, Sandbox {} on {} first: another home's on a shared Store, which only it can judge",
                foreign.len(),
                hint(&first.row, "sandbox"),
                hint(&first.row, "machine"),
            );
            Verdict::found(Status::Notice, MOUNT_HOLDERS, message).evidence(evidence(&foreign))
        }
    }
}

/// `settle` then `release` of each holder, as the repair call takes them;
/// None when a holder names no project or Branch (a name the doctor did
/// not observe is never filled) or the remedy has no proof.
fn remedy(store: &str, orphans: &[&Holder]) -> Option<Remedy> {
    let mut steps = Vec::new();
    let mut sandboxes = BTreeSet::new();
    for holder in orphans {
        let (project, branch) = names(&holder.row)?;
        let op = holder.row.get_text("operation")?;
        for action in ["settle", "release"] {
            let args = SdkValue::map([
                ("project", SdkValue::text(format!("{store}/{project}"))),
                ("branch", SdkValue::text(&branch)),
                ("action", SdkValue::text(action)),
                ("op", SdkValue::text(op)),
                ("expect_dead", SdkValue::Bool(true)),
            ]);
            steps.push(Step {
                call: CALL,
                args,
                safety: Safety::Disruptive,
            });
        }
        sandboxes.insert(hint(&holder.row, "sandbox").to_owned());
    }
    let sandboxes: Vec<String> = sandboxes.into_iter().collect();
    let impact = format!(
        "ends the Store's mount admission of {} holder(s) left by Sandbox {}: nothing mounts through them, and the Branch they hold can then be removed and the Store compacted",
        orphans.len(),
        sandboxes.join(", ")
    );
    Remedy::proven(REMEDY, steps, impact)
}

/// The repair an operator runs for a holder only this home's records say
/// ended, and what to know first; None when it names no project or Branch.
fn repair_by_hand(store: &str, holder: &Holder) -> Option<String> {
    let (project, branch) = names(&holder.row)?;
    let op = holder.row.get_text("operation")?;
    let project = shell_word(&format!("{store}/{project}"));
    let branch = shell_word(&branch);
    let line = |action: &str| {
        format!("`layerfs store repair-mount-holders {project} {branch} {action} --op {op}`")
    };
    Some(format!(
        "once you know no other copy of this home runs that Sandbox, {} then {} end it",
        line("settle"),
        line("release")
    ))
}

/// Whether this home's records alone prove the place `row` names ended, by
/// the rule admission judges a place with. `false` when the row or the home
/// says too little.
fn ended(view: &PlaceView, row: &SdkValue) -> bool {
    let text = |key: &str| row.get_text(key).map(str::to_owned);
    let place = view.record(row.get_text("machine"), row.get_text("sandbox"));
    let authority = PlaceAuthority {
        machine_incarnation: text("machine_incarnation"),
        sandbox_generation: text("sandbox_generation"),
    };
    authority.liveness(Some(&place)) == Liveness::Dead
}

/// Whether this home records, or recorded, the Sandbox `row` names.
fn owns(view: &PlaceView, row: &SdkValue) -> bool {
    match (row.get_text("machine"), row.get_text("sandbox")) {
        (Some(machine), Some(sandbox)) => {
            (view.sandboxes()).contains_key(&(machine.to_owned(), sandbox.to_owned()))
        }
        _ => false,
    }
}

/// The project and Branch `row` names, when it names both.
fn names(row: &SdkValue) -> Option<(String, String)> {
    Some((
        row.get_text("project")?.to_owned(),
        row.get_text("branch")?.to_owned(),
    ))
}

fn hint<'a>(row: &'a SdkValue, key: &str) -> &'a str {
    row.get_text(key).unwrap_or("unknown")
}

/// `{ holders, holder_count }`: the first [`SHOWN`] holders, each its
/// names, its row status and its liveness.
fn evidence(holders: &[&Holder]) -> SdkValue {
    let shown = holders.iter().take(SHOWN).map(|holder| {
        let text = |key: &str| SdkValue::opt_text(holder.row.get_text(key));
        SdkValue::map([
            ("operation", text("operation")),
            ("project", text("project")),
            ("branch", text("branch")),
            ("workspace", text("workspace")),
            ("sandbox", text("sandbox")),
            ("machine", text("machine")),
            (
                "status",
                text(if holder.row.get("status").is_some() {
                    "status"
                } else {
                    "state"
                }),
            ),
            ("liveness", SdkValue::opt_text(holder.liveness.clone())),
        ])
    });
    SdkValue::map([
        ("holders", SdkValue::List(shown.collect())),
        (
            "holder_count",
            SdkValue::Int(i64::try_from(holders.len()).unwrap_or(i64::MAX)),
        ),
    ])
}

fn items(page: &SdkValue) -> &[SdkValue] {
    match page.get("items") {
        Some(SdkValue::List(items)) => items,
        _ => &[],
    }
}

fn incomplete() -> Verdict {
    unjudged(
        Reason::Incomplete,
        format!("more than {LIMIT} mount holders: the rest were not checked"),
    )
}

fn unjudged_verdict(count: usize) -> Verdict {
    unjudged(
        Reason::Lost,
        format!(
            "{count} mount holder(s) of this home name no Branch the repair's preview could judge"
        ),
    )
}

/// `not_checked` for `reason`, saying why in `message`.
fn unjudged(reason: Reason, message: impl Into<String>) -> Verdict {
    Verdict {
        message: Some(message.into()),
        ..Verdict::unchecked(reason, Some(MOUNT_HOLDERS))
    }
}

/// A read or preview the Store refused: `busy` when an operation holds it,
/// else `lost`; its code is the evidence.
fn refused(refusal: &SdkRefusal) -> Verdict {
    let reason = match refusal.code.as_str() {
        "Busy" | "InUse" => Reason::Busy,
        _ => Reason::Lost,
    };
    Verdict {
        evidence: SdkValue::map([("code", SdkValue::text(refusal.code.as_str()))]),
        ..unjudged(
            reason,
            format!("its mount holders cannot be judged: {}", refusal.message),
        )
    }
}
