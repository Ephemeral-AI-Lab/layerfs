//! Classify both original sides. Applying these choices belongs to the merge plan.
use crate::lookup::{self as args, history};
use crate::store::CatalogHints;
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_content::merge::{decide_units, unit_changes, UnitReport, Units};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_storage::Save;

pub(crate) fn decide(
    save: &Save<'_>,
    hints: &CatalogHints<'_>,
    units: &Units,
    [base, ours, theirs]: [FilesystemRootId; 3],
) -> Result<Vec<UnitReport>, SdkRefusal> {
    let content = |error| match hints.failure.take() {
        Some(failure) => history(failure),
        None => args::content(error),
    };
    // Ours first: when ours changed no unit, no unit can be two-sided, so
    // theirs is not classified at all.

    let left = unit_changes(save, Some(hints), base, ours, units).map_err(content)?;
    if !left.iter().any(|unit| unit.changed > 0) {
        return Ok(Vec::new());
    }
    let right = unit_changes(save, Some(hints), base, theirs, units).map_err(content)?;
    Ok(decide_units(units, &left, &right))
}
