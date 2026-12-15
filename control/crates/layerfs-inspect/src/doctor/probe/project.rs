//! The project probe (layerfs-project#227 §2.3, 2 s; moved from
//! `store/project.rs` without its data audit, which is `project verify`
//! from S2): its record (`project.record`), the Store's own list
//! (`project.listed`, the match `project get` makes), and the manifest the
//! project's Sandboxes read (`project.manifest`,
//! Ephemeral-AI-Lab/layerfs#749): the home's record for a sqlite Store this
//! computer runs (the decision `ProjectRecord::ready` shares with `project
//! get`), the worker's copy for a sqlite Store on a worker machine (the
//! worker op `store.diagnose`, [`super::store::worker`]); a PostgreSQL
//! Store keeps it in its database. One verdict as the Store probe gives it
//! ([`Findings`]). No finding has a proven remedy (D6): `project delete` is
//! destructive and no call restores the home's manifest; a machine's copy
//! is rebuilt by a `store move` to the machine the Store is on, which the
//! finding names without a proof.
use super::store::{worker, Findings};
use super::Probe;
use crate::doctor::verdict::{Reason, Status, Verdict};
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::state::State;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::record::identity;
use layerfs_store::admin::record::store::{StoreRecord, StoreRef};
use layerfs_store::admin::route::executor::{self, Executor};
use layerfs_store::data::project::record::intent::{DELETE, INIT};
use layerfs_store::data::project::record::project::ProjectRecord;
use layerfs_store::data::project::status::live;
use layerfs_store::data::project::status::state as project_state;

/// The project's record cannot be read.
pub const RECORD: &str = "project.record";
/// The home's record and the Store's list disagree.
pub const LISTED: &str = "project.listed";
/// Its manifest is missing or incomplete (Ephemeral-AI-Lab/layerfs#749).
pub const MANIFEST: &str = "project.manifest";

/// Why a missing manifest has no remedy.
pub const NO_MANIFEST_FIX: &str = "no call restores a project's manifest (Ephemeral-AI-Lab/layerfs#749); `project delete` would remove the project";

/// Probes project `probe.node`, `<store>/<project>`.
pub fn probe(probe: &Probe<'_>) -> Verdict {
    let Some((store, name)) = probe.node.id.parts() else {
        return record_error(
            "its name is not <store>/<project>".to_owned(),
            SdkValue::Null,
        );
    };
    let handle = probe.node.id.name.as_str();
    let found = StoreRecord::read(probe.home, store).and_then(|found| {
        let found = found.ok_or_else(|| {
            layerfs_home::reply::outcome::refused("NotFound", format!("no Store {store}"))
        })?;
        Ok((found, ProjectRecord::read(probe.home, store, name)?))
    });
    let (record, project) = match found {
        Ok(found) => found,
        Err(refusal) => {
            return record_error(refusal.message.clone(), code(&refusal));
        }
    };
    let mut findings = Findings::default();
    let Some(project) = project else {
        // an entry the Store lists that the home does not record is a
        // stray entry; one it does not list either is no project at all
        return match live::projects_before(probe.home, store, &record, probe.deadline) {
            Ok(listed) if listed.iter().any(|item| item.name == name) => Verdict::found(
                Status::Notice,
                LISTED,
                "the Store lists it, but the home has no record of it",
            )
            .evidence(listing(false, true)),
            Err(refusal) => unmade(probe, LISTED, "the Store's project list", &refusal),
            Ok(_) => record_error(
                format!("the home has no record of {handle}"),
                SdkValue::map([("recorded", SdkValue::Bool(false))]),
            ),
        };
    };
    // the record's own operation first, as `project get` reads it: a
    // running Init has no manifest yet and is not listed
    match project_state::held(store, name, &project) {
        Some(State::Busy {
            name: op, phase, ..
        }) => {
            return Verdict {
                message: Some(format!("a {op} of {handle} is running ({phase})")),
                ..Verdict::unchecked(Reason::Busy, Some(RECORD))
            }
        }
        Some(_) => {
            let no_fix = match project.op().as_ref().map(|op| op.name()) {
                Some(INIT) => {
                    "no proven remedy (D6): rerun `project init` with the same folder (or run a Store maintenance call such as `store compact`) to settle it against the Store (read calls leave `op` untouched), and no proof test covers that yet"
                }
                Some(DELETE) => {
                    "no proven remedy (D6): rerun `project delete` to settle it (read calls leave `op` untouched), and no proof test covers that yet"
                }
                _ => {
                    "no proven remedy (D6): rerun `project init` or `project delete` to settle it (read calls leave `op` untouched), and no proof test covers that yet"
                }
            };
            return Verdict::found(
                Status::Error,
                RECORD,
                format!("an operation on {handle} stopped part-way"),
            )
            .evidence(SdkValue::map([("reason", SdkValue::text("unresolved"))]))
            .no_fix(no_fix);
        }
        None => {}
    }
    if let Some(verdict) = findings.see(listed(probe, &record, &project, name)) {
        return verdict;
    }
    match findings.see(manifest(probe, &record, &project, (store, name))) {
        Some(verdict) => verdict,
        None => findings.end(),
    }
}

/// `project.listed`: the Store's own list holds the project its record
/// names, by its stack id, or by its name for a record without one.
fn listed(probe: &Probe<'_>, store: &StoreRecord, project: &ProjectRecord, name: &str) -> Verdict {
    match live::projects_before(probe.home, store.name(), store, probe.deadline) {
        Ok(projects) => match live::find(project, name, &projects) {
            Some(_) => Verdict::ok(),
            None => Verdict::found(
                Status::Notice,
                LISTED,
                "on record, but the Store does not list it",
            )
            .evidence(listing(true, false)),
        },
        Err(refusal) => unmade(probe, LISTED, "the Store's project list", &refusal),
    }
}

/// `project.manifest`: the manifest the project's Sandboxes read.
fn manifest(
    probe: &Probe<'_>,
    store: &StoreRecord,
    project: &ProjectRecord,
    (store_name, name): (&str, &str),
) -> Verdict {
    let Ok(StoreRef::Sqlite { .. }) = store.store_ref() else {
        return Verdict::ok();
    };
    let machine = store.machine().unwrap_or_default();
    match executor::on_machine_read(probe.home, &machine) {
        Ok(Executor::Local) => match project.ready(probe.home, store) {
            Ok(()) => Verdict::ok(),
            Err(refusal) => incomplete(refusal.message, "home"),
        },
        Ok(Executor::Worker(_)) => {
            let identity = match identity::identity_in(store) {
                Ok(identity) => identity,
                Err(refusal) => return unmade(probe, MANIFEST, "its Store's id", &refusal),
            };
            let extra = vec![("project", SdkValue::text(name))];
            match worker::ask(probe, (store_name, &machine), &identity, extra) {
                Ok(answer) => {
                    let state = answer.get("manifest");
                    let word = state.and_then(|s| s.get_text("state"));
                    let why = state.and_then(|s| s.get_text("message"));
                    match word {
                        Some("complete") => Verdict::ok(),
                        Some(_) => incomplete(
                            why.unwrap_or("no complete project manifest").to_owned(),
                            &format!("machine {machine}"),
                        )
                        .no_fix(worker_fix(store_name, &machine)),
                        None => Verdict {
                            message: Some("the worker's answer names no manifest".to_owned()),
                            ..Verdict::unchecked(Reason::Lost, Some(MANIFEST))
                        },
                    }
                }
                Err(refusal) => unmade(
                    probe,
                    MANIFEST,
                    &format!("machine {machine}'s worker"),
                    &refusal,
                ),
            }
        }
        Err(refusal) => unmade(probe, MANIFEST, &format!("machine {machine}"), &refusal),
    }
}

/// `project.manifest` failed: the copy `on` holds is missing or incomplete.
fn incomplete(why: String, on: &str) -> Verdict {
    let message = format!("its manifest, as the {on} holds it, is not complete: {why}");
    Verdict::found(Status::Error, MANIFEST, message)
        .evidence(SdkValue::map([("on", SdkValue::text(on))]))
        .no_fix(NO_MANIFEST_FIX)
}

/// Why a machine's missing or incomplete copy has no proven remedy, and the
/// call that writes it: a `store move` to the machine the Store is already
/// on rebuilds the entries its worker keeps from the Store file there (a
/// Store moved there before `store move` wrote them).
fn worker_fix(store: &str, machine: &str) -> String {
    format!(
        "no proven remedy (D6): `layerfs store move {store} {machine}` rebuilds the project entries machine {machine} keeps from the Store it holds (a Workspace mount of the project there writes its entry too), and no doctor proof test covers that yet",
        store = shell_word(store),
        machine = shell_word(machine),
    )
}

/// `project.record` failed with `message`; no remedy: `project delete` is
/// destructive, and the data may be intact.
fn record_error(message: String, evidence: SdkValue) -> Verdict {
    Verdict::found(Status::Error, RECORD, message)
        .evidence(evidence)
        .no_fix("`project delete` would remove the project and its data may be intact; no automatic call repairs an unreadable or missing record")
}

fn listing(recorded: bool, listed: bool) -> SdkValue {
    SdkValue::map([
        ("recorded", SdkValue::Bool(recorded)),
        ("listed", SdkValue::Bool(listed)),
    ])
}

fn code(refusal: &SdkRefusal) -> SdkValue {
    SdkValue::map([("code", SdkValue::text(refusal.code.as_str()))])
}

/// Check `check` could not be made: `what` was not read. `busy` when an
/// operation holds it, else `lost`; the Store's own node says why.
fn unmade(probe: &Probe<'_>, check: &'static str, what: &str, refusal: &SdkRefusal) -> Verdict {
    let reason = match refusal.code.as_str() {
        _ if probe.cancelled() => Reason::Cancelled,
        "Timeout" => Reason::Timeout,
        _ if probe.expired() => Reason::Timeout,
        "Busy" => Reason::Busy,
        _ => Reason::Lost,
    };
    Verdict {
        message: Some(format!("{what} was not read: {}", refusal.message)),
        evidence: code(refusal),
        ..Verdict::unchecked(reason, Some(check))
    }
}
