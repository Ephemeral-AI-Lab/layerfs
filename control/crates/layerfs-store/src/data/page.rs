//! Page rows and optional filters shared by Commit and file reads.
use layerfs_protocol::sdk::SdkValue;

/// Translate rows from a Store method into a page of public results.
pub(super) fn items(value: &SdkValue, each: impl Fn(&SdkValue) -> SdkValue) -> SdkValue {
    match value.get("items") {
        Some(SdkValue::List(items)) => SdkValue::List(items.iter().map(each).collect()),
        _ => SdkValue::List(Vec::new()),
    }
}

pub(super) fn text(value: &Option<String>) -> SdkValue {
    value.clone().map_or(SdkValue::Null, SdkValue::Text)
}
