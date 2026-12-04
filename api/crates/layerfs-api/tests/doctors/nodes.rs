//! What the doctor tests read of an answer (layerfs-project#227 §3.2):
//! one call's answer and its progress events, and a node found by its id
//! anywhere in the nested lists of either form.
#![allow(dead_code)]
use layerfs_api::NodeKind;
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

pub fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

/// One call: its answer or `code: message`, and its progress events.
pub fn call(
    home: &Path,
    name: &str,
    pairs: &[(&str, SdkValue)],
) -> (Result<SdkValue, String>, Vec<SdkValue>) {
    let args = (pairs.iter())
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect();
    let mut events = Vec::new();
    let answer = layerfs_api::call(
        Some(crate::root::root_of(home)),
        name,
        SdkValue::Map(args),
        &mut |event| events.push(event),
    )
    .map_err(|refusal| format!("{}: {}", refusal.code, refusal.message));
    (answer, events)
}

/// The short form.
pub fn short(home: &Path, name: &str, pairs: &[(&str, SdkValue)]) -> SdkValue {
    (call(home, name, pairs).0).unwrap_or_else(|why| panic!("{name}: {why}"))
}

/// The long form (`--detail`).
pub fn long(home: &Path, name: &str, pairs: &[(&str, SdkValue)]) -> SdkValue {
    let mut pairs = pairs.to_vec();
    pairs.push(("detail", SdkValue::Bool(true)));
    short(home, name, &pairs)
}

pub const FULL: (&str, SdkValue) = ("full", SdkValue::Bool(true));

pub fn keys(value: &SdkValue) -> Vec<&str> {
    match value {
        SdkValue::Map(fields) => fields.iter().map(|(key, _)| key.as_str()).collect(),
        _ => Vec::new(),
    }
}

pub fn list<'a>(value: &'a SdkValue, key: &str) -> &'a [SdkValue] {
    match value.get(key) {
        Some(SdkValue::List(items)) => items,
        _ => &[],
    }
}

/// A node's id: its `id`, else `<kind>:<name>` from the word that names it.
pub fn id_of(node: &SdkValue) -> Option<String> {
    if let Some(id) = node.get_text("id") {
        return Some(id.to_owned());
    }
    NodeKind::ALL.iter().find_map(|kind| {
        let name = node.get_text(kind.word())?;
        Some(match kind {
            NodeKind::Home => "home".to_owned(),
            kind => format!("{}:{name}", kind.word()),
        })
    })
}

/// The node `id` anywhere in an answer, the root included.
pub fn find<'a>(node: &'a SdkValue, id: &str) -> Option<&'a SdkValue> {
    if id_of(node).as_deref() == Some(id) {
        return Some(node);
    }
    for kind in NodeKind::ALL {
        for child in list(node, kind.list()) {
            if let Some(found) = find(child, id) {
                return Some(found);
            }
        }
    }
    None
}

/// The node `id`, which must be there.
pub fn node<'a>(answer: &'a SdkValue, id: &str) -> &'a SdkValue {
    find(answer, id).unwrap_or_else(|| panic!("no node {id}: {answer:?}"))
}

/// A node's own status word (`ok` when the short form left it out).
pub fn status(node: &SdkValue) -> &str {
    node.get_text("status").unwrap_or("ok")
}

/// The dependency a `not_checked` node names: `(<kind>, <name>, status)`.
pub fn blocked_by(node: &SdkValue) -> Option<(String, String, String)> {
    let SdkValue::Map(fields) = node.get("blocked_by")? else {
        return None;
    };
    let (kind, name) = fields.iter().find(|(key, _)| key != "status")?;
    let name = match name {
        SdkValue::Text(name) => name.clone(),
        _ => return None,
    };
    let status = node.get("blocked_by")?.get_text("status")?.to_owned();
    Some((kind.clone(), name, status))
}

/// Checks the long form's root as §3.2 says it: its kind word and `id`, its
/// status, `observed_at` and `took_ms`, and the call's entry says its answer
/// is made by the doctor.
pub fn check_root(call: &str, long: &SdkValue, id: &str) {
    assert_eq!(id_of(long).as_deref(), Some(id), "{long:?}");
    for key in ["status", "observed_at", "took_ms"] {
        assert!(long.get(key).is_some(), "{call}: no `{key}`: {long:?}");
    }
    let form = layerfs_api::find(call).unwrap().form.unwrap();
    assert!(form.made, "{call}");
    for key in [
        "status",
        "check",
        "message",
        "remedy",
        "observed_at",
        "took_ms",
    ] {
        assert!(form.long.contains(&key), "{call}: `{key}` is not declared");
    }
}

/// The progress events' nodes, in order: each event is `{ phase, done,
/// total, node }`.
pub fn progressed(events: &[SdkValue]) -> Vec<SdkValue> {
    (events.iter())
        .filter_map(|event| event.get("progress"))
        .map(|progress| {
            for key in ["phase", "done", "total"] {
                assert!(progress.get(key).is_some(), "{key}: {progress:?}");
            }
            progress.get("node").cloned().unwrap_or_default()
        })
        .collect()
}
