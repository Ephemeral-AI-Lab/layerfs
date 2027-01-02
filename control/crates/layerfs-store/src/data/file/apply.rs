//! `file.apply`: several changes as one Commit, all or none, each change
//! checked and named as the Store takes it.
use super::read::run;
use super::requests::FileApply;
use super::write::{answer, base, mode, of_change, on_main};
use super::Change;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{invalid_input, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// The fields a change of `file.apply` may have.
const CHANGE_FIELDS: [&str; 13] = [
    "action",
    "patch",
    "op",
    "path",
    "from",
    "to",
    "overwrite",
    "content",
    "old_string",
    "new_string",
    "replace_all",
    "mode",
    "recursive",
];

/// Each op a change of `file.apply` may name, with the fields it takes
/// besides `op`; an op not here is the Store's to name as unknown.
const OPS: [(&str, &[&str]); 8] = [
    ("write", &["path", "content", "mode"]),
    ("edit", &["path", "old_string", "new_string", "replace_all"]),
    ("patch", &["path", "action", "patch", "mode"]),
    ("mkdir", &["path", "mode"]),
    ("chmod", &["path", "mode"]),
    ("rm", &["path", "recursive"]),
    ("cp", &["path", "to", "from", "overwrite"]),
    ("mv", &["from", "to"]),
];

/// A `mode` that is not text, named by what it was given as, never as
/// Rust `Debug` text.
fn not_text_mode(value: &SdkValue) -> SdkRefusal {
    let given = match value {
        SdkValue::Int(number) => format!("the number {number} (give it as text)"),
        SdkValue::Bool(value) => format!("{value}"),
        SdkValue::Bytes(_) => "bytes".to_owned(),
        SdkValue::List(_) => "a list".to_owned(),
        SdkValue::Map(_) => "a map".to_owned(),
        SdkValue::Text(_) | SdkValue::Null => "text".to_owned(),
    };
    invalid_input(format!(
        "`mode` is octal text of four digits, 0000 to 7777, such as 0644; not {given}"
    ))
}

/// Check names before dropping nulls. Rust callers can supply duplicates,
/// including a null `op` followed by a second, different value.
fn validate(fields: &[(String, SdkValue)]) -> Result<(), SdkRefusal> {
    let mut operation = None;
    for (index, (name, value)) in fields.iter().enumerate() {
        if !CHANGE_FIELDS.contains(&name.as_str()) {
            return Err(invalid_input(format!(
                "`{name}` is not a change field; a change uses {}",
                CHANGE_FIELDS.join(", ")
            )));
        }
        if fields[..index].iter().any(|(held, _)| held == name) {
            return Err(invalid_input(format!(
                "`{name}` is given twice in one change"
            )));
        }
        if let ("op", SdkValue::Text(op)) = (name.as_str(), value) {
            operation = OPS.iter().find(|(known, _)| op == *known);
        }
    }
    if let Some((op, allowed)) = operation {
        for (name, value) in fields {
            if name != "op" && !matches!(value, SdkValue::Null) && !allowed.contains(&name.as_str())
            {
                return Err(invalid_input(format!(
                    "`{name}` is not a field of op `{op}`, which takes {}",
                    allowed.join(", ")
                )));
            }
        }
    }
    Ok(())
}

/// One change under the Store's names, with a numeric mode and
/// non-recursive removal unless the caller explicitly requests recursion.
pub(crate) fn change(change: &Change) -> Result<SdkValue, SdkRefusal> {
    owned_change(change.fields.clone())
}

/// [`change`] of fields the caller gives up: each value is moved, never
/// copied (a streamed `file apply` holds one change at a time).
pub(crate) fn owned_change(mut fields: Vec<(String, SdkValue)>) -> Result<SdkValue, SdkRefusal> {
    validate(&fields)?;
    fields.retain(|(_, value)| !matches!(value, SdkValue::Null));
    let mut copy = false;
    let mut removal = false;
    for (name, value) in &mut fields {
        match (name.as_str(), &*value) {
            ("content", SdkValue::Bytes(_)) => "bytes".clone_into(name),
            ("old_string", _) => "oldText".clone_into(name),
            ("new_string", _) => "newText".clone_into(name),
            ("replace_all", _) => "replaceAll".clone_into(name),
            ("mode", SdkValue::Text(text)) => {
                *value = mode(Some(text))?.map_or(SdkValue::Null, SdkValue::Int);
            }
            ("mode", other) => return Err(not_text_mode(other)),
            ("op", SdkValue::Text(op)) => {
                copy |= op == "cp";
                removal |= op == "rm";
            }
            _ => {}
        }
    }
    if copy {
        copy_fields(&mut fields)?;
    }
    if removal && !fields.iter().any(|(name, _)| name == "recursive") {
        fields.push(("recursive".to_owned(), SdkValue::Bool(false)));
    }
    Ok(SdkValue::Map(fields))
}

/// A `cp` change's fields under the Store's names: it takes `file.cp`'s,
/// the path copied as `path` and the Branch or Commit it is copied as as
/// `from`, which the Store calls `from` and `at`.
fn copy_fields(fields: &mut [(String, SdkValue)]) -> Result<(), SdkRefusal> {
    if !fields.iter().any(|(name, _)| name == "path") {
        return Err(invalid_input("a cp change names the path copied as `path`, and the Branch or Commit it is copied as as `from`",
        ));
    }
    for (name, _) in fields.iter_mut() {
        match name.as_str() {
            "from" => "at".clone_into(name),
            "path" => "from".clone_into(name),
            _ => {}
        }
    }
    Ok(())
}

/// A change of `file.apply` as its refusal names it: `changes[1] (edit
/// /src/app.js)`, its index in the list and, when the refusal gives them,
/// its `op` and `path`.
fn label(index: usize, detail: &SdkValue) -> String {
    let named: Vec<&str> = ["op", "path"]
        .iter()
        .filter_map(|key| detail.get_text(key))
        .collect();
    match named.is_empty() {
        true => format!("changes[{index}]"),
        false => format!("changes[{index}] ({})", named.join(" ")),
    }
}

/// `file.apply`: several changes as one Commit, all or none. A refused
/// change is named in the refusal's message by its index in the list.
pub fn apply(home: &Path, events: &mut Events<'_>, request: &FileApply) -> Outcome {
    let changes = (request.changes.iter().enumerate())
        .map(|(index, given)| {
            change(given).map_err(|refusal| {
                let refusal = with_index(refusal, index);
                of_change(refusal, label)
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut args = base(&request.branch, &request.guard);
    args.boolean("showChanges", Some(true))
        .boolean("createParents", Some(true))
        .boolean("unifiedPatch", request.unified_patch.then_some(true))
        .put("changes", SdkValue::List(changes));
    let value = run(home, events, &request.project, "file.apply", args)
        .map_err(|refusal| of_change(on_main(refusal, &request.project), label))?;
    Ok(answer(&value, None))
}

/// `refusal` with `index` in its detail, as the Store names a refused change.
pub(crate) fn with_index(mut refusal: SdkRefusal, index: usize) -> SdkRefusal {
    let index = SdkValue::Int(i64::try_from(index).unwrap_or(i64::MAX));
    refusal.detail = match std::mem::take(&mut refusal.detail) {
        SdkValue::Map(mut fields) => {
            fields.push(("index".to_owned(), index));
            SdkValue::Map(fields)
        }
        _ => SdkValue::map([("index", index)]),
    };
    refusal
}
