//! `store.format`'s evidence (moved from `store/schema.rs`, #804 §2): the
//! format a Store's shallow cut read, or the engine's words for one it
//! could not.
use layerfs_home::reply::values::map_of;
use layerfs_protocol::sdk::SdkValue;
pub use layerfs_store::admin::status::formats::sqlite_evidence as sqlite_format;

/// What a format this build does not read is told with.
pub const HINT: &str = "this build does not read its schema; use the LayerFS build that wrote it, or restore a backup under a new Store name";

/// `fields` with the shallow cut's `format` (`{ version, latest, status,
/// raw, variant }` or `{ error }`) beside them.
pub fn with_format(mut fields: Vec<(&str, SdkValue)>, format: Option<&SdkValue>) -> SdkValue {
    if let Some(format) = format {
        fields.push(("format", format.clone()));
    }
    map_of(fields)
}
