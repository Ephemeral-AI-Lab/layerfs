//! `home.layout` (from `home/doctor.rs`'s layout part): the home's folder
//! is one this build reads (`layerfs_home::disk::detect`), and, once the
//! records are read, the id `layerfs.json` holds matches the home id and
//! provider names the records keep ([`super::host_identity`]). Nothing is
//! opened or written: a home not made yet is no finding.
//!
//! Today's fix lines (move the folder aside, name the root, adopt the
//! data) are no remedy: none is proven by a test (D6), so each finding
//! carries a `no_fix_reason` that says what a person can do.
use super::scan::Scanned;
use crate::doctor::verdict::{Status, Verdict};
use layerfs_home::disk::{detect, Layout};
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

/// The check code.
pub const LAYOUT: &str = "home.layout";

/// What the layout says of the home.
pub(super) enum Read {
    /// No home yet: nothing to read.
    Empty,
    /// A current home, with its id.
    Current(String),
}

fn found(message: impl Into<String>, evidence: SdkValue, no_fix: &str) -> Verdict {
    (Verdict::found(Status::Error, LAYOUT, message).evidence(evidence)).no_fix(no_fix)
}

fn shown(home: &Path, layout: &str) -> SdkValue {
    SdkValue::map([
        ("path", SdkValue::text(home.display().to_string())),
        ("layout", SdkValue::text(layout)),
    ])
}

/// The home's layout, or its `home.layout` error.
// A probe ends with one Verdict; boxing it would buy nothing.
#[allow(clippy::result_large_err)]
pub(super) fn read(home: &Path) -> Result<Read, Verdict> {
    // `detect` refuses only a read the system refused, which may be a real
    // 2.0 home, or a development home that keeps another era's records
    let layout = match detect(home) {
        Ok(layout) => layout,
        Err(refusal) => {
            if let Some(records) = refusal.detail.get("legacy_host_records") {
                let evidence = SdkValue::map([
                    ("path", SdkValue::text(home.display().to_string())),
                    ("records", records.clone()),
                ]);
                let reason = "no proven remedy (D6): a development home's records of another era are moved aside by hand";
                return Err(found(refusal.message, evidence, reason));
            }
            let evidence = SdkValue::map([
                ("path", SdkValue::text(home.display().to_string())),
                ("code", SdkValue::text(&refusal.code)),
            ]);
            let reason = "no remedy: the system refused the read, so the cause is the home folder's permissions or mount";
            return Err(found(refusal.message, evidence, reason));
        }
    };
    match layout {
        Layout::Empty => Ok(Read::Empty),
        Layout::Current(file) => Ok(Read::Current(file.id)),
        Layout::Foreign => Err(found(
            "not a LayerFS 2.0 home: this build writes nothing in it",
            shown(home, "foreign"),
            "no proven remedy (D6): moving the folder aside and making a new home is not a LayerFS call",
        )),
        // a LayerFS root opened as a home: its home is its `home/`
        Layout::Container => Err(found(
            layerfs_home::disk::layout::container(home).message,
            shown(home, "container"),
            "no remedy: name the folder as the LayerFS root (LAYERFS_ROOT), not as a home",
        )),
        // a machine's worker root is not a home, and moving a data disk
        // would empty its volume (layerfs-project#752, c5)
        Layout::WorkerRoot => Err(found(
            "a machine's worker root, not a LayerFS 2.0 home: this build writes nothing in it",
            shown(home, "worker_root"),
            "no remedy: point LAYERFS_ROOT at your LayerFS root; a worker root is never moved",
        )),
        // a home that lost its `layerfs.json`: its data is there, never
        // moved aside (layerfs-project#752, c6)
        Layout::DataWithoutMarker => Err(found(
            "a LayerFS home's data with no layerfs.json: this build writes nothing in it",
            shown(home, "data_without_marker"),
            "no proven remedy (D6): `home init --adopt` writes the marker and keeps the data, and no proof test covers it yet",
        )),
    }
}

/// `home.layout`'s second part, once the records are read: a record whose
/// home id or provider name this home's id does not give. The record or
/// the id belongs to another home, and moving this one aside is no repair.
pub(super) fn identity(home: &Path, home_id: &str, records: &Scanned) -> Option<Verdict> {
    let conflict = super::host_identity::mismatch(home, home_id, records)?;
    let message = format!(
        "{} records the {} {:?}, but this home's id gives {:?}: the record or layerfs.json comes from another home",
        conflict.path.display(),
        conflict.what,
        conflict.recorded,
        conflict.expected
    );
    let evidence = SdkValue::map([
        ("path", SdkValue::text(conflict.path.display().to_string())),
        ("compared", SdkValue::text(conflict.what)),
        ("recorded", SdkValue::text(&conflict.recorded)),
        ("expected", SdkValue::text(&conflict.expected)),
    ]);
    let reason = "no remedy: use the home the record belongs to, or remove the record by hand";
    Some(found(message, evidence, reason))
}
