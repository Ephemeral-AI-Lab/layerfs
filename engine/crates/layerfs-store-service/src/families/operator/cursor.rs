//! Positions in operator lists, authenticated against the exact list and head.
use crate::{filesystem::paged::continuation, lookup, store::Store};
use layerfs_history::NodeId;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

pub(super) fn after(
    store: &Store,
    args: &SdkValue,
    query: &SdkValue,
) -> Result<Option<NodeId>, SdkRefusal> {
    let token = match args.get("after") {
        None | Some(SdkValue::Null) => return Ok(None),
        Some(SdkValue::Text(_))
            if args
                .get("pagePos")
                .is_some_and(|pos| *pos != SdkValue::Null) =>
        {
            return Err(lookup::invalid("after cannot be combined with pagePos"))
        }
        Some(SdkValue::Text(token)) => token,
        Some(_) => return Err(lookup::invalid("after must be a continuation token")),
    };
    let state = continuation::decode(store, token, query)?;
    let node = state
        .get_text("node")
        .ok_or_else(|| lookup::invalid("invalid operator continuation position"))?;
    lookup::node(node).map(Some)
}

pub(super) fn next(
    store: &Store,
    query: SdkValue,
    node: Option<&str>,
) -> Result<SdkValue, SdkRefusal> {
    match node {
        Some(node) => continuation::encode(
            store,
            query,
            SdkValue::map([("node", SdkValue::text(node))]),
        ),
        None => Ok(SdkValue::Null),
    }
}

/// The answer bytes of a page's other fields, its cursor at full size: every
/// node's text is one length, so `node` measures any page's cursor.
pub(super) fn reserve(query: &SdkValue, node: NodeId) -> Result<usize, SdkRefusal> {
    let state = SdkValue::map([("node", SdkValue::text(lookup::node_text(node)))]);
    let token = crate::filesystem::paged::continuation::token_bytes(query.clone(), state)?;
    let fields = SdkValue::map([
        ("items", SdkValue::List(Vec::new())),
        ("hasMore", SdkValue::Bool(true)),
        ("nextPagePos", SdkValue::Int(i64::MAX)),
        ("nextAfter", SdkValue::Null),
    ]);
    Ok(crate::filesystem::facts::value_bytes(&fields) + token)
}
