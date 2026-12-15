//! `file.cp`: a path copied, as one Commit.
use super::requests::FileCp;
use super::write::{base, commit};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::Outcome;
use std::path::Path;

/// `file.cp`: a path copied, a folder with everything in it, as one Commit:
/// as the Branch's head holds it, or as `from` (a Branch, `main` or a
/// Commit) holds it, read at the one Commit `from` stands at when the call
/// starts. The Store reads and writes the bytes; none pass through here.
pub fn cp(home: &Path, events: &mut Events<'_>, request: &FileCp) -> Outcome {
    let mut args = base(&request.branch, &request.guard);
    args.text("from", &request.path)
        .text("to", &request.to)
        .opt("at", request.from.as_deref())
        .boolean("overwrite", request.overwrite.then_some(true));
    commit(home, events, &request.project, "file.cp", args)
}
