//! `file.apply`: several changes as one Commit, all or none, each change
//! checked and named as the Store takes it.
use super::read::run;
use super::requests::FileApply;
use super::write::{answer, base, mode, of_change, on_main};
use super::Change;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{refused, Outcome};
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
    refused(
        "InvalidInput",
        format!("`mode` is octal text of four digits, 0000 to 7777, such as 0644; not {given}"),
    )
}

/// One change of `file.apply` as the Store takes it: each field named
/// once, under the Store's names, only those of its op, a null one left
/// out as if not given, its mode a number, and a removal that is not
/// recursive unless it says so.
pub(crate) fn change(change: &Change) -> Result<SdkValue, SdkRefusal> {
    owned_change(change.fields.clone())
}

/// [`change`] of fields the caller gives up: each value is moved, never
/// copied (a streamed `file apply` holds one change at a time).
pub(crate) fn owned_change(input: Vec<(String, SdkValue)>) -> Result<SdkValue, SdkRefusal> {
    // each name a known one, given once: a name given twice could hide the
    // op from the check below (`op: null`, then `op: "write"`); JSON readers
    // refuse it, a Rust caller may not. Known names first, so the scan for a
    // repeat stays within CHANGE_FIELDS however wide the record
    for (index, (name, _)) in input.iter().enumerate() {
        if !CHANGE_FIELDS.contains(&name.as_str()) {
            return Err(refused(
                "InvalidInput",
                format!(
                    "`{name}` is not a change field; a change uses {}",
                    CHANGE_FIELDS.join(", ")
                ),
            ));
        }
        if input[..index].iter().any(|(held, _)| held == name) {
            return Err(refused(
                "InvalidInput",
                format!("`{name}` is given twice in one change"),
            ));
        }
    }
    let own = (input.iter().find(|(name, _)| name == "op"))
        .and_then(|(_, op)| {
            OPS.iter()
                .find(|(known, _)| matches!(op, SdkValue::Text(op) if op == *known))
        })
        .copied();
    let mut fields = Vec::with_capacity(input.len() + 1);
    for (name, value) in input {
        // a null field is one not given: `rm` with `recursive: null` is not recursive
        if value == SdkValue::Null {
            continue;
        }
        let foreign = |(_, own): &(&str, &[&str])| name != "op" && !own.contains(&name.as_str());
        if let Some((op, own)) = own.filter(foreign) {
            return Err(refused(
                "InvalidInput",
                format!(
                    "`{name}` is not a field of op `{op}`, which takes {}",
                    own.join(", ")
                ),
            ));
        }
        let field = match (name.as_str(), value) {
            ("content", value @ SdkValue::Bytes(_)) => ("bytes", value),
            ("old_string", value) => ("oldText", value),
            ("new_string", value) => ("newText", value),
            ("replace_all", value) => ("replaceAll", value),
            ("mode", SdkValue::Text(text)) => match mode(Some(&text))? {
                Some(bits) => ("mode", SdkValue::Int(bits)),
                None => ("mode", SdkValue::Null),
            },
            ("mode", other) => return Err(not_text_mode(&other)),
            (other, value) => (other, value),
        };
        fields.push((field.0.to_owned(), field.1));
    }
    let op = |fields: &[(String, SdkValue)], name: &str| {
        (fields.iter()).any(|(held, value)| held == "op" && *value == SdkValue::text(name))
    };
    if op(&fields, "cp") {
        copy_fields(&mut fields)?;
    }
    let removal = op(&fields, "rm");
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
        return Err(refused(
            "InvalidInput",
            "a cp change names the path copied as `path`, and the Branch or Commit it is copied as as `from`",
        ));
    }
    for (name, _) in fields.iter_mut() {
        match name.as_str() {
            "from" => *name = "at".to_owned(),
            "path" => *name = "from".to_owned(),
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
