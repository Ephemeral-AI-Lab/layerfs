//! Merge units of a Branch merge (#352 F-057).
//!
//! Each side's changes from the base are classified per unit, then a side
//! that lost a unit both sides changed has its changes there reverted to
//! the base in the merge's Save. Per-side construction records are isolated.
//! An outer set of records shares link choices and conflict keys. The ordinary
//! merge then runs on the reverted roots, so a decided unit comes whole from
//! the side with the later write. Incompatible parent and child decisions
//! conflict before ordinary merge.
use crate::lookup::{self as args, history};
use crate::store::{CatalogHints, Store};
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_content::merge::{
    classify_units, decide_units, revert_units_with_peer, Conflict, RevertInput, RevertPeer, Side,
    UnitChecks, UnitReport, Units,
};
use layerfs_content::{ConstructionCapacities, ConstructionPolicy, ContentResult};
use layerfs_protocol::sdk::{self, SdkRefusal};
use layerfs_storage::Save;
use layerfs_telemetry::timer::{Active, TimingScope};

/// The merge's sides with lost units reverted, and the decided units.
pub(crate) struct Decided {
    pub(crate) ours: FilesystemRootId,
    pub(crate) theirs: FilesystemRootId,
    pub(crate) reports: Vec<UnitReport>,
    pub(crate) total: usize,
    pub(crate) conflicts: Vec<Conflict>,
}

/// One merge's inputs to its units.
pub(crate) struct Sides<'a> {
    pub(crate) base: FilesystemRootId,
    pub(crate) ours: FilesystemRootId,
    pub(crate) theirs: FilesystemRootId,
    pub(crate) policy: ConstructionPolicy,
    pub(crate) capacities: &'a ConstructionCapacities,
}

/// Classifies and decides the units, then prepares both roots for ordinary merge.
pub(crate) fn decide(
    store: &Store,
    save: &Save<'_>,
    hints: &CatalogHints<'_>,
    units: &Units,
    sides: &Sides<'_>,
    fresh: &mut dyn FnMut() -> ContentResult<u64>,
    timing: &TimingScope<'_, Active>,
) -> Result<Decided, SdkRefusal> {
    let content = |error| match hints.failure.take() {
        Some(failure) => history(failure),
        None => args::content(error),
    };
    // Ours first: when ours changed no unit, no unit can be two-sided, so
    // theirs is not classified at all.
    let ((ours, ours_dirs), (theirs, theirs_dirs)) = timing.child("units.classify").run(|_| {
        let ours =
            classify_units(save, Some(hints), sides.base, sides.ours, units).map_err(content)?;
        let theirs = if ours.0.iter().any(|unit| unit.changed > 0) {
            classify_units(save, Some(hints), sides.base, sides.theirs, units).map_err(content)?
        } else {
            (vec![Default::default(); units.len()], Default::default())
        };
        Ok::<_, SdkRefusal>((ours, theirs))
    })?;
    let mut reports = decide_units(units, &ours, &theirs);

    let mut roots = [sides.ours, sides.theirs];
    let peers = [
        (Side::Ours, sides.theirs, ours_dirs, theirs_dirs),
        (Side::Theirs, sides.ours, theirs_dirs, ours_dirs),
    ];
    let (outcome, failure) = store
        .merge_records(|shared| {
            let mut checks = UnitChecks::new(shared, sdk::conflict_prefix_limit());
            for (index, (this, peer, side_dirs, directories)) in peers.into_iter().enumerate() {
                let mut lost = vec![false; units.len()];
                let mut peer_lost = vec![false; units.len()];
                for report in &reports {
                    lost[report.unit] = report.kept != this;
                    peer_lost[report.unit] = report.kept == this;
                }
                let peer = RevertPeer {
                    side: this,
                    checks: &mut checks,
                    root: peer,
                    local: side_dirs,
                    directories,
                    lost: &peer_lost,
                };
                if !lost.contains(&true) && !peer.may_need_directory(units) {
                    continue;
                }
                let input = RevertInput {
                    base: sides.base,
                    side: roots[index],
                    units,
                    lost: &lost,
                    hints: Some(hints),
                    policy: sides.policy,
                    capacities: sides.capacities,
                };
                let (reverted, scratch) = timing
                    .child("units.revert")
                    .run(|timing| {
                        store.merge_records(|records| {
                            revert_units_with_peer(
                                save,
                                &mut save.sink(),
                                &input,
                                peer,
                                fresh,
                                Some(records),
                                timing,
                            )
                        })
                    })
                    .map_err(args::failed)?;
                let reverted = reverted.map_err(|error| match (hints.failure.take(), scratch) {
                    (Some(failure), _) => history(failure),
                    (None, Some(failure)) => args::merge_failure(failure),
                    (None, None) => args::content(error),
                })?;
                for report in &mut reports {
                    report.cross_links += reverted.cross_links[report.unit];
                }
                roots[index] = reverted.root;
            }
            Ok::<_, SdkRefusal>(checks.finish())
        })
        .map_err(args::failed)?;
    if let Some(error) = failure {
        return Err(args::merge_failure(error));
    }
    let (total, conflicts) = outcome?;
    Ok(Decided {
        ours: roots[0],
        theirs: roots[1],
        reports,
        total,
        conflicts,
    })
}
