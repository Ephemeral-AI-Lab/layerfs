//! `file.edit`.
use crate::families::args::{commit, invalid, single, Answer};
use crate::StoreService;
use layerfs_protocol::sdk::SdkValue;

/// `edit(path, { oldText, newText }, { branch })`: one Commit replacing the one occurrence of a text in a file.
pub fn edit(service: &StoreService, args: &SdkValue) -> Answer {
    match args.get("edits") {
        None => commit(service, args, &[single(args, "edit")]),
        Some(SdkValue::List(changes))
            if !changes.is_empty()
                && changes
                    .iter()
                    .all(|change| change.get_text("op") == Some("edit")) =>
        {
            commit(service, args, changes)
        }
        _ => Err(invalid("expected one or more edit pairs")),
    }
}
