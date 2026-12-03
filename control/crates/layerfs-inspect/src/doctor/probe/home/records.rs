//! `home.record` (from `home/records.rs` and `home/findings.rs`): what the
//! scan found ([`super::scan`]) and the checks on what it read: broken
//! references (a Sandbox whose Store or machine has no record, a sqlite
//! Store on a machine with no record), intents whose owner is gone with
//! their outcome not known, and the host worker's folders. They read
//! files of this computer only and connect to nothing.
//!
//! The node has one verdict (the first finding); its evidence lists every
//! finding, the first [`SHOWN`] in full, so one doctor run names them all.
//! What only an interrupted operation leaves (a stale Store lease, a
//! partial copy of a transfer or move) is swept by LayerFS and is no
//! finding.
use super::scan::Scanned;
use crate::doctor::remedy::{Remedy, Safety, Step};
use crate::doctor::verdict::{Status, Verdict};
use layerfs_home::disk::paths;
use layerfs_home::record::intent::{Op, Standing};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::record::store::StoreRef;
use std::path::Path;

/// The check code.
pub const RECORD: &str = "home.record";

/// How many findings the evidence shows in full.
pub const SHOWN: usize = 16;

/// Why no call settles an intent.
const INTENT: &str = "no proven remedy (D6): the call that settles an unresolved operation is not yet proven to clear it";
/// Why no call restores a reference.
const REFERENCE: &str = "no proven remedy (D6): restoring the record it names, or removing what names it, is not yet proven by a test";

/// A call that may one day repair a finding, emitted only once
/// [`crate::doctor::remedy::PROOFS`] names its proof.
pub(super) struct Candidate {
    id: &'static str,
    step: Step,
    impact: String,
}

/// One finding: an error on the entity `kind` `name`.
pub(super) struct Finding {
    kind: String,
    name: String,
    message: String,
    no_fix: &'static str,
    detail: Option<SdkValue>,
    candidate: Option<Candidate>,
}

impl Finding {
    /// A finding on `(kind, name)` with no proven remedy, for `no_fix`.
    pub(super) fn new((kind, name): (&str, &str), message: String, no_fix: &'static str) -> Self {
        Finding {
            kind: kind.to_owned(),
            name: name.to_owned(),
            message,
            no_fix,
            detail: None,
            candidate: None,
        }
    }

    /// With `detail`: the values it rests on.
    pub(super) fn detail(mut self, detail: SdkValue) -> Self {
        self.detail = Some(detail);
        self
    }

    /// With the destructive call `call` `{ key: value }` as its candidate
    /// remedy `id`.
    pub(super) fn candidate(
        mut self,
        id: &'static str,
        call: &'static str,
        key: &str,
        value: &str,
    ) -> Self {
        let impact = format!("removes {key} {value} and what it holds");
        let step = Step {
            call,
            args: SdkValue::map([(key, SdkValue::text(value))]),
            safety: Safety::Destructive,
        };
        self.candidate = Some(Candidate { id, step, impact });
        self
    }

    fn evidence(&self) -> SdkValue {
        let mut fields = vec![
            ("kind".to_owned(), SdkValue::text(&self.kind)),
            ("name".to_owned(), SdkValue::text(&self.name)),
            ("message".to_owned(), SdkValue::text(&self.message)),
        ];
        if let Some(detail) = &self.detail {
            fields.push(("detail".to_owned(), detail.clone()));
        }
        SdkValue::Map(fields)
    }
}

/// The findings so far, in the order the checks made them.
#[derive(Default)]
pub(super) struct Findings(Vec<Finding>);

impl Findings {
    /// Adds `finding`.
    pub(super) fn add(&mut self, finding: Finding) {
        self.0.push(finding);
    }

    /// The verdict of check `check`: none when nothing was found, else the
    /// first finding, with every finding counted and the first [`SHOWN`]
    /// listed in its evidence.
    pub(super) fn verdict(self, check: &'static str) -> Option<Verdict> {
        let count = self.0.len();
        let mut all = self.0.into_iter();
        let first = all.next()?;
        let mut shown = vec![first.evidence()];
        shown.extend(all.take(SHOWN - 1).map(|finding| finding.evidence()));
        let evidence = SdkValue::map([
            ("kind", SdkValue::text(&first.kind)),
            ("name", SdkValue::text(&first.name)),
            ("problems_count", SdkValue::Int(count as i64)),
            ("problems", SdkValue::List(shown)),
        ]);
        let remedy = (first.candidate)
            .and_then(|found| Remedy::proven(found.id, vec![found.step], found.impact));
        let verdict = Verdict::found(Status::Error, check, first.message).evidence(evidence);
        Some(verdict.remedy(remedy, first.no_fix))
    }
}

/// The built-in machines exist with or without a record.
fn built_in(machine: &str) -> bool {
    layerfs_home::names::BUILT_IN.contains(&machine)
}

/// The checks on what the scan read.
pub(super) fn check(home: &Path, scanned: &Scanned, findings: &mut Findings) {
    for machine in &scanned.machines {
        if let Some(op) = machine.op() {
            intent(("machine", machine.name()), &op, findings);
        }
    }
    for store in &scanned.stores {
        let name = store.name();
        let entity = ("store", name);
        if let Some(op) = store.op() {
            intent(entity, &op, findings);
        }
        match store.store_ref() {
            Err(refusal) => {
                let record = paths::store_record(home, name);
                let message = format!(
                    "Store {name}'s record cannot be read: {}; no call reads it",
                    refusal.message
                );
                let detail = SdkValue::map([
                    ("path", SdkValue::text(record.display().to_string())),
                    ("code", SdkValue::text(&refusal.code)),
                ]);
                let reason = "no proven remedy (D6): `store remove` needs a readable record; repair it by hand";
                findings.add(Finding::new(entity, message, reason).detail(detail));
            }
            Ok(StoreRef::Sqlite { machine, .. }) => {
                if !built_in(machine) && !scanned.machine_names.contains(machine) {
                    let message = format!(
                        "Store {name} is on machine {machine}, which has no record; no call reaches it"
                    );
                    let detail = SdkValue::map([
                        ("machine", SdkValue::text(machine)),
                        ("machine_record", SdkValue::text("absent")),
                    ]);
                    findings.add(Finding::new(entity, message, REFERENCE).detail(detail));
                }
            }
            Ok(StoreRef::Postgres { .. }) => {}
        }
    }
    sandboxes(scanned, findings);
    #[cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
    worker_directory(home, findings);
}

/// Sandboxes: their intents, and the Store and machine they name.
fn sandboxes(scanned: &Scanned, findings: &mut Findings) {
    for sandbox in &scanned.sandboxes {
        let name = sandbox.name();
        let entity = ("sandbox", name);
        if let Some(op) = sandbox.op() {
            intent(entity, &op, findings);
        }
        // records layout 4: each daemon's Store must have a record
        for store in sandbox.stores() {
            if !scanned.store_names.contains(store.as_str()) {
                let message = format!("its record names Store {store}, which has no record");
                let finding = Finding::new(entity, message, REFERENCE)
                    .detail(reference("store", &store))
                    .candidate("sandbox.remove_dangling", "sandbox.remove", "sandbox", name);
                findings.add(finding);
            }
        }
        let machine = sandbox.machine();
        if !machine.is_empty() && !built_in(machine) && !scanned.machine_names.contains(machine) {
            let message = format!("its record names machine {machine}, which has no record");
            let finding = Finding::new(entity, message, REFERENCE)
                .detail(reference("machine", machine))
                .candidate("sandbox.remove_dangling", "sandbox.remove", "sandbox", name);
            findings.add(finding);
        }
    }
}

/// The detail of a reference that has no record.
fn reference(reference: &str, expected: &str) -> SdkValue {
    SdkValue::map([
        ("reference", SdkValue::text(reference)),
        ("expected", SdkValue::text(expected)),
    ])
}

/// An intent whose owner is gone with its outcome not known. A live
/// owner's intent and a certain one hold nothing to report.
fn intent(entity: (&str, &str), op: &Op, findings: &mut Findings) {
    let (kind, name) = entity;
    if op.standing() != Standing::Unresolved {
        return;
    }
    let message = format!(
        "{kind} {name} has an unresolved {} ({}, phase {}): its outcome is not known",
        op.name(),
        op.id(),
        op.phase()
    );
    let detail = SdkValue::map([
        ("op", SdkValue::text(op.name())),
        ("phase", SdkValue::text(op.phase())),
        ("op_id", SdkValue::text(op.id())),
        ("standing", SdkValue::text("unresolved")),
    ]);
    findings.add(Finding::new(entity, message, INTENT).detail(detail));
}

/// The host worker's folders: their owner and modes, as a host worker
/// start checks them. A link or a mode others may use is the scan's
/// finding already: the same folder is not named twice.
#[cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
fn worker_directory(home: &Path, findings: &mut Findings) {
    use std::os::unix::fs::MetadataExt;
    let host = layerfs_home::names::HOST_MACHINE;
    let directory = paths::machine_dir(home, host);
    if std::fs::symlink_metadata(&directory).is_err() {
        return;
    }
    let scanned = [home.to_owned(), home.join("machine"), directory.clone()]
        .iter()
        .any(|folder| {
            std::fs::symlink_metadata(folder).is_ok_and(|m| m.is_symlink() || m.mode() & 0o076 != 0)
        });
    if scanned {
        return;
    }
    let verified = layerfs_machine::route::HostPaths::new(home)
        .and_then(|paths| paths.check_worker_directories());
    if let Err(error) = verified {
        let detail = SdkValue::map([
            ("path", SdkValue::text(directory.display().to_string())),
            ("code", SdkValue::text(&error.code)),
        ]);
        let reason = "no proven remedy (D6): no LayerFS call changes the owner or mode of the host worker's folders";
        findings.add(Finding::new(("machine", host), error.message, reason).detail(detail));
    }
}
