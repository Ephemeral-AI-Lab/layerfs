//! The durable `record.json` of one side of a Sandbox (design D, #848 §6.5).
//!
//! A named registration re-reads the record of **the side that registers**
//! inside its shared kind-5 name key: on `native` the home's
//! `sandbox/<name>/record.json`, on docker the worker root's same file. The
//! re-read is the authority; the `MountPlace` the caller built before the lock
//! is only a hint. This module is the one decoder both the Store daemon (which
//! registers) and the sweep (which checks both sides) use, so the two agree on
//! what "present", "absent" and "unreadable" mean.
use crate::disk::read_record;
use std::path::Path;

/// What one side's `sandbox/<name>/` holds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SideRecord {
    /// A readable record, with the facts a registration compares: the machine
    /// it runs on and the generation its create minted (a worker's own record
    /// keeps the values its caller sent).
    Present {
        /// The record's `machine` field, empty when the record names none.
        machine: String,
        /// The record's `generation` field, when it names one. A place-less
        /// registration has no generation to compare and only needs presence.
        generation: Option<String>,
    },
    /// No record file. A registration refuses this `Busy`; the sweep treats it
    /// as "this side is gone" and requires same-generation evidence before it
    /// deletes anything.
    Absent,
    /// A record file that cannot be read or decoded. A registration refuses
    /// `Busy`; the sweep writes `left(record-unreadable)` and deletes nothing,
    /// because a record it cannot read may be a live one.
    Unreadable,
}

/// Reads one side's record: `side` is that side's `sandbox/<name>` directory.
#[must_use]
pub fn read_side(side: &Path) -> SideRecord {
    let path = side.join("record.json");
    if !path.exists() {
        return SideRecord::Absent;
    }
    match read_record(&path) {
        Ok(Some(value)) => SideRecord::Present {
            machine: value.get_text("machine").unwrap_or("").to_owned(),
            generation: value
                .get_text("generation")
                .filter(|generation| !generation.is_empty())
                .map(str::to_owned),
        },
        // A readable file that is not a record, and a record that cannot be
        // read, are both "unreadable": never "absent", never a candidate for a
        // delete by name.
        Ok(None) => SideRecord::Unreadable,
        Err(_) => SideRecord::Unreadable,
    }
}

/// The generation a [`SideRecord`] names, for a caller comparing sides.
impl SideRecord {
    /// The record's generation, if it is present and names one.
    #[must_use]
    pub fn generation(&self) -> Option<&str> {
        match self {
            Self::Present { generation, .. } => generation.as_deref(),
            _ => None,
        }
    }

    /// The record's machine, if it is present.
    #[must_use]
    pub fn machine(&self) -> Option<&str> {
        match self {
            Self::Present { machine, .. } => Some(machine.as_str()),
            _ => None,
        }
    }

    /// True when the side holds a readable record.
    #[must_use]
    pub fn present(&self) -> bool {
        matches!(self, Self::Present { .. })
    }
}

/// Why a named registration refuses the record it re-read: absent, unreadable,
/// or a machine/generation that differs from the hint the mount carried.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reread {
    /// The record is present and names the hint's machine and generation (or
    /// the hint carried none).
    Admitted,
    /// No record on the registering side: the Sandbox was removed while the
    /// mount waited for the key.
    Absent,
    /// A record that cannot be read: refusing is the only safe answer.
    Unreadable,
    /// A record whose machine or generation differs from the hint: the name was
    /// removed and recreated (G+1), or the mount is stale.
    Mismatch,
}

/// The `reread_in_lock` of design D: compares one side's record with the
/// mount's hint. A placed mount compares machine and generation; a place-less
/// one (a `None` generation hint) only needs a present, readable record. An
/// empty machine on either side is no comparison, never a refusal.
#[must_use]
pub fn reread(side: &Path, machine: Option<&str>, generation: Option<&str>) -> Reread {
    match read_side(side) {
        SideRecord::Absent => Reread::Absent,
        SideRecord::Unreadable => Reread::Unreadable,
        SideRecord::Present {
            machine: recorded,
            generation: current,
        } => {
            if let Some(hint) = machine {
                if !recorded.is_empty() && recorded != hint {
                    return Reread::Mismatch;
                }
            }
            match (generation, current.as_deref()) {
                (Some(hint), Some(current)) if hint != current => Reread::Mismatch,
                // A placed hint with no generation in the record is a
                // mismatch: the record cannot confirm the generation.
                (Some(_), None) => Reread::Mismatch,
                _ => Reread::Admitted,
            }
        }
    }
}
