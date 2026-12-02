//! Runs the home node's checks in probe order.
use super::super::Probe;
use super::{disk, layout, records, scan};
use crate::doctor::verdict::{Reason, Status, Verdict};
use layout::Read;

/// The probe.
pub fn probe(probe: &Probe<'_>) -> Verdict {
    let home = probe.home;
    if probe.expired() {
        return Verdict::unchecked(Reason::Timeout, Some(layout::LAYOUT));
    }
    let id = match layout::read(home) {
        Err(verdict) => return verdict,
        Ok(Read::Empty) => None,
        Ok(Read::Current(id)) => Some(id),
    };
    if let Some(id) = id {
        let mut findings = records::Findings::default();
        let scanned = match scan::scan(home, &mut findings) {
            Ok(scanned) => scanned,
            Err(refusal) => {
                let message = format!(
                    "the home's records could not all be read: {}",
                    refusal.message
                );
                let evidence = layerfs_protocol::sdk::SdkValue::map([
                    (
                        "path",
                        layerfs_protocol::sdk::SdkValue::text(home.display().to_string()),
                    ),
                    ("code", layerfs_protocol::sdk::SdkValue::text(&refusal.code)),
                ]);
                let reason = "no remedy: the system refused a read of the home's folders";
                let verdict = Verdict::found(Status::Error, records::RECORD, message);
                return verdict.evidence(evidence).no_fix(reason);
            }
        };
        if probe.expired() {
            return Verdict::unchecked(Reason::Timeout, Some(records::RECORD));
        }
        if let Some(verdict) = layout::identity(home, &id, &scanned) {
            return verdict;
        }
        records::check(home, &scanned, &mut findings);
        if let Some(verdict) = findings.verdict(records::RECORD) {
            return verdict;
        }
    }
    disk::check(home, probe).unwrap_or_else(Verdict::ok)
}
