//! A remedy step's shell words (layerfs-project#227 §2.4), derived from
//! the call table as `layerfs help` prints the call: `layerfs <family>
//! <call>`, its positionals in the table's order, then each option given as
//! `--<name> <value>` (a true flag alone, a Commit message as `-m`, a
//! repeated option once per `K=V`). When a positional starts with a dash,
//! options come first, then `--` and all positionals. A step the shell cannot say is None,
//! and the doctor then shows no `fix` for it: a call that is not in the
//! table, an argument it does not declare, a required one left out, a
//! value read from stdin (content, JSON or a secret) or a function.
use crate::dispatch::table::{self, Arg, Families, Kind};
use layerfs_inspect::doctor::remedy::Step;
use layerfs_protocol::sdk::SdkValue;

/// One argument's value as one shell word.
fn word(value: &SdkValue) -> Option<String> {
    match value {
        SdkValue::Text(text) => Some(text.clone()),
        SdkValue::Int(n) => Some(n.to_string()),
        SdkValue::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Whether the shell takes this argument's value only from stdin or not at
/// all.
fn unsayable(arg: &Arg) -> bool {
    arg.shell.is_some() || matches!(arg.kind, Kind::Content | Kind::Function)
}

/// The shell words of `step` (`["layerfs", "store", "repair-mount-holders",
/// ..]`); `call` may spell its call with `-` or `_`.
pub(crate) fn argv(families: Families, step: &Step) -> Option<Vec<String>> {
    let entry = table::find(families, &step.call.replace('-', "_"))?;
    let given: &[(String, SdkValue)] = match &step.args {
        SdkValue::Map(fields) => fields,
        SdkValue::Null => &[],
        _ => return None,
    };
    if given.iter().any(|(name, _)| entry.arg(name).is_none()) {
        return None;
    }
    let value = |name: &str| {
        (given.iter())
            .find(|(held, _)| held == name)
            .map(|(_, value)| value)
            .filter(|value| **value != SdkValue::Null)
    };
    let mut words = vec![
        "layerfs".to_owned(),
        entry.family.to_owned(),
        entry.call.replace('_', "-"),
    ];
    // positionals in order; an optional one left out ends them (only
    // optional ones follow it)
    let mut ended = false;
    let mut positionals = Vec::new();
    for arg in entry.args {
        match value(arg.name) {
            Some(_) if ended || unsayable(arg) || arg.kind == Kind::Json => return None,
            Some(given) => positionals.push(word(given)?),
            None if arg.optional => ended = true,
            None => return None,
        }
    }
    let needs_end = positionals
        .iter()
        .any(|word| word.starts_with('-') && word != "-");
    if !needs_end {
        words.append(&mut positionals);
    }
    for arg in entry.options {
        let Some(given) = value(arg.name) else {
            if arg.required {
                return None;
            }
            continue;
        };
        if unsayable(arg) {
            return None;
        }
        let flag = format!("--{}", arg.name.replace('_', "-"));
        match (arg.kind, given) {
            (Kind::Bool, SdkValue::Bool(true)) => words.push(flag),
            (Kind::Bool, SdkValue::Bool(false)) => {}
            (Kind::Json, SdkValue::Map(pairs)) if arg.repeat => {
                for (key, inner) in pairs {
                    words.push(flag.clone());
                    words.push(format!("{key}={}", word(inner)?));
                }
            }
            (Kind::Text, SdkValue::List(items)) if arg.repeat => {
                for item in items {
                    words.push(flag.clone());
                    words.push(word(item)?);
                }
            }
            (Kind::Json, json) => {
                words.push(flag);
                words.push(crate::dispatch::json::print(json));
            }
            (Kind::Text, given) if arg.name == "message" => {
                words.push("-m".to_owned());
                words.push(word(given)?);
            }
            (_, given) => {
                words.push(flag);
                words.push(word(given)?);
            }
        }
    }
    if needs_end {
        words.push("--".to_owned());
        words.append(&mut positionals);
    }
    Some(words)
}
