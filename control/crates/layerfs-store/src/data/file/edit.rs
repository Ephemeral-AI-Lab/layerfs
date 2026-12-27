//! `file.edit`: one text, or every occurrence of it, replaced in a file.
use super::read::{run, take};
use super::requests::FileEdit;
use super::write::{answer, base, kept, of_change, on_main, word};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{with_fix, Outcome};
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

/// `file.edit`: one text, or with `replace_all` every occurrence of it,
/// replaced in a file, as one Commit. More than one occurrence without
/// `replace_all` is refused with a `fix` that adds it and keeps the call's
/// guards and message.
pub fn edit(home: &Path, events: &mut Events<'_>, request: &FileEdit) -> Outcome {
    let mut args = base(&request.branch, &request.guard);
    let edits = request
        .edits
        .iter()
        .map(|(old, new)| {
            SdkValue::map([
                ("op", SdkValue::text("edit")),
                ("path", SdkValue::text(&request.path)),
                ("oldText", SdkValue::text(old)),
                ("newText", SdkValue::text(new)),
                ("replaceAll", SdkValue::Bool(request.replace_all)),
            ])
        })
        .collect();
    args.put("edits", SdkValue::List(edits))
        .boolean("showChanges", Some(true));
    let value = run(home, events, &request.project, "file.edit", args).map_err(|refusal| {
        match refusal.code == "AmbiguousMatch" {
            true if request.edits.len() == 1 && !request.replace_all => with_fix(
                refusal,
                format!(
                    "layerfs file edit {} {} {} --old-string {} --new-string {} --replace-all{}",
                    word(&request.project),
                    word(&request.branch),
                    word(&request.path),
                    word(&request.edits[0].0),
                    word(&request.edits[0].1),
                    kept(&request.guard),
                ),
            ),
            _ => match request.edits.len() {
                1 => on_main(refusal, &request.project),
                pairs => of_change(on_main(refusal, &request.project), |index, _| {
                    format!("--old-string {} of {pairs}", index.saturating_add(1))
                }),
            },
        }
    })?;
    // without --replace-all exactly one occurrence was replaced
    let replaced = match take(&value, "replaced") {
        SdkValue::Null => SdkValue::Int(1),
        counted => counted,
    };
    Ok(answer(&value, Some(replaced)))
}
