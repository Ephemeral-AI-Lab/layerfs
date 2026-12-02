//! The one room rule of the two disk checks (moved from `machine/room.rs`,
//! D10): `home.disk` (the disk that holds the home) and `machine.disk` (a
//! machine's data disk). A disk with less than [`ROOM`] free is nearly
//! full, a warning: it works, and the next Store, image or Commit may not
//! fit. The free bytes are the evidence, as `disk_free_bytes`.
use crate::doctor::verdict::{Status, Verdict};
use layerfs_protocol::sdk::SdkValue;

/// Free bytes under which a disk is nearly full: 2 GiB.
pub const ROOM: u64 = 2 << 30;

/// Why no call frees space.
const NO_FIX: &str = "no proven remedy (D6): no LayerFS call is proven to free space on a disk";

/// `bytes` as a person reads them: GiB with one decimal, else MiB.
pub fn shown(bytes: u64) -> String {
    const GIB: f64 = (1u64 << 30) as f64;
    const MIB: f64 = (1u64 << 20) as f64;
    let value = bytes as f64;
    match bytes >= 1 << 30 {
        true => format!("{:.1} GiB", value / GIB),
        false => format!("{:.0} MiB", value / MIB),
    }
}

/// The warning of check `check` on `disk` (`its data disk`, `the disk
/// that holds the home`) with `free` bytes free, when it is under
/// [`ROOM`]; `evidence` gains `disk_free_bytes`. None when there is room.
pub fn room(
    check: &'static str,
    disk: &str,
    free: u64,
    evidence: Vec<(&'static str, SdkValue)>,
) -> Option<Verdict> {
    if free >= ROOM {
        return None;
    }
    let message = format!(
        "{disk} has {} free; under {} it is nearly full",
        shown(free),
        shown(ROOM)
    );
    let bytes = i64::try_from(free).map_or(SdkValue::Null, SdkValue::Int);
    let mut fields: Vec<(String, SdkValue)> = (evidence.into_iter())
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    fields.push(("disk_free_bytes".to_owned(), bytes));
    let verdict = Verdict::found(Status::Warning, check, message).evidence(SdkValue::Map(fields));
    Some(verdict.no_fix(NO_FIX))
}
