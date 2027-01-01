//! Saved-read snapshot anchors (`at`).
use crate::{filesystem::root::Snap, history::saved, lookup as args, store::Store};
use layerfs_protocol::sdk::SdkValue;
use std::sync::Arc;

/// Every saved read publishes its exact immutable anchor, including legacy
/// calls, built from the node's record the resolve kept (#818 R2).
pub fn pin(
    store: &Arc<Store>,
    snap: &Snap,
    record: &args::NodeRecord,
    recorded: &Option<Option<String>>,
    answer: args::Answer,
) -> args::Answer {
    super::reply::finish(pinned_fields(store, snap, record, recorded, answer)?)
}

pub fn pinned_fields(
    store: &Arc<Store>,
    snap: &Snap,
    record: &args::NodeRecord,
    recorded: &Option<Option<String>>,
    answer: args::Answer,
) -> Result<Vec<(String, SdkValue)>, layerfs_protocol::sdk::SdkRefusal> {
    let SdkValue::Map(mut fields) = answer? else {
        return Err(args::failed("saved read response must be a map"));
    };
    let at = saved::reference_of(store, snap.node, record, recorded.as_ref())?;
    fields.push(("at".into(), at));
    Ok(fields)
}
