//! A call's arguments checked against its table entry before any effect:
//! every name known, every required positional and option present, every value of its
//! kind. Sizes become whole bytes. A Commit-id argument given empty is
//! refused as the Store refuses any text that is no Commit id, so no route
//! reads it as left out. Front ends strip their functions
//! (`on_progress`, exec sinks) before the call reaches the library.
use crate::dispatch::table::{Call, Kind};
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

/// `args` as the call's checked fields, in the table's order.
pub fn check(call: &Call, args: SdkValue) -> Result<Vec<(String, SdkValue)>, SdkRefusal> {
    let fields = match args {
        SdkValue::Map(fields) => fields,
        SdkValue::Null => Vec::new(),
        _ => return Err(invalid(call, "arguments must be named fields")),
    };
    for (name, _) in &fields {
        match call.arg(name) {
            Some(arg) if arg.kind != Kind::Function => {}
            _ => return Err(invalid(call, &format!("unknown argument `{name}`"))),
        }
    }
    let mut out = Vec::with_capacity(fields.len());
    for arg in call.args.iter().chain(call.options) {
        let value = fields
            .iter()
            .find(|(name, _)| name == arg.name)
            .map(|(_, value)| value.clone())
            .unwrap_or(SdkValue::Null);
        if matches!(value, SdkValue::Null) {
            if !arg.optional || arg.required {
                return Err(invalid(call, &format!("`{}` is required", arg.name)));
            }
            continue;
        }
        let value = match &value {
            SdkValue::List(items) if arg.repeat && arg.kind == Kind::Text => {
                if items.is_empty() || !items.iter().all(|value| matches!(value, SdkValue::Text(_)))
                {
                    return Err(invalid(
                        call,
                        &format!("`{}` must be text or a nonempty list of text", arg.name),
                    ));
                }
                value
            }
            _ => kind(call, arg.name, arg.kind, value)?,
        };
        // an empty Commit id is a mistake, never a guard left out
        if arg.commit_id && matches!(&value, SdkValue::Text(text) if text.is_empty()) {
            return Err(layerfs_store_service::history::resolve::not_an_id(""));
        }
        out.push((arg.name.to_owned(), value));
    }
    Ok(out)
}

fn kind(call: &Call, name: &str, kind: Kind, value: SdkValue) -> Result<SdkValue, SdkRefusal> {
    let ok = match (&kind, &value) {
        (Kind::Name | Kind::Text, SdkValue::Text(_)) => true,
        (Kind::Image, SdkValue::Text(text)) => !text.trim().is_empty(),
        (Kind::Project, SdkValue::Text(text)) => {
            layerfs_home::names::project(text)
                .map_err(|refusal| refused("InvalidInput", refusal))?;
            true
        }
        (Kind::Int, SdkValue::Int(_)) | (Kind::Bool, SdkValue::Bool(_)) => true,
        (Kind::Json, _) => true,
        (Kind::Content, SdkValue::Text(_) | SdkValue::Bytes(_)) => true,
        (Kind::Size, SdkValue::Int(n)) => *n >= 0,
        (Kind::Size, SdkValue::Text(text)) => {
            let bytes = size(text)
                .ok_or_else(|| invalid(call, &format!("`{name}` is a size such as 512M or 8G")))?;
            return Ok(SdkValue::Int(bytes));
        }
        _ => false,
    };
    if ok {
        Ok(value)
    } else {
        Err(invalid(
            call,
            &format!("`{name}` must be {}", describe(kind)),
        ))
    }
}

/// Bytes from `512`, `64K`, `512M` or `8G` (powers of 1024).
pub fn size(text: &str) -> Option<i64> {
    let text = text.trim();
    let (digits, unit) = match text.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => text.split_at(i),
        None => (text, ""),
    };
    let n: i64 = digits.parse().ok()?;
    let scale: i64 = match unit {
        "" => 1,
        "K" | "k" => 1 << 10,
        "M" | "m" => 1 << 20,
        "G" | "g" => 1 << 30,
        _ => return None,
    };
    n.checked_mul(scale)
}

fn describe(kind: Kind) -> &'static str {
    match kind {
        Kind::Name | Kind::Text => "text",
        Kind::Project => "a project, <store>/<project>",
        Kind::Int => "a whole number",
        Kind::Bool => "true or false",
        Kind::Json => "JSON",
        Kind::Image => "an image: a sha256 digest, Docker image Id or Docker reference",
        Kind::Content => "text or bytes",
        Kind::Size => "a size such as 512M or 8G",
        Kind::Function => "a function",
    }
}

fn invalid(call: &Call, why: &str) -> SdkRefusal {
    refused("InvalidInput", format!("{}: {why}", call.name()))
}
