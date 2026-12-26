//! Whether a downloaded backup holds all that the Store it would replace
//! holds. An older file, a bucket's file rolled back to an earlier version,
//! and one that went another way do not: restoring them in place would drop
//! work the bucket may hold nowhere else.
use crate::admin::status::state::outdated_fix;
use crate::words;
use layerfs_history::HistoryError;
use layerfs_home::disk::paths;
use layerfs_home::names::StoreName;
use layerfs_home::reply::outcome::{failed, refused, with_fix};
use layerfs_persistence::{lost, outdated_store, upgradable_store, Losses, Lost};
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;

/// Refuses `Conflict` unless the backup at `staged`, downloaded from file
/// `file` of `bucket`, holds all that Store `store` does. The caller holds
/// the Store's `op`, so what is read here is what an install would replace.
pub(super) fn covered(
    home: &Path,
    store: &str,
    bucket: &str,
    file: &str,
    staged: &Path,
) -> Result<(), SdkRefusal> {
    let refusal = match lost(&paths::store_file(home, store), staged) {
        Ok(losses) if losses.count == 0 => return Ok(()),
        Ok(losses) => refused(
            "Conflict",
            format!(
                "restoring {file} over Store {store} would {}; nothing was replaced; restore the file under a new name",
                in_words(&losses)
            ),
        ),
        Err(HistoryError::Busy) => {
            return Err(refused(
                "Busy",
                format!("Store {store} is held by another writer; nothing was replaced"),
            ))
        }
        Err(error) => {
            let why = words::history(&error);
            // the download is in this build's format already: an older one
            // is the Store's, and once it is upgraded the two compare
            if let Some(version) = outdated_store(&why).filter(|found| upgradable_store(found)) {
                let refusal = failed(format!(
                    "Store {store} is of an older format than this build's, so the bucket's {file} cannot be compared with it; nothing was replaced; upgrade the Store, then restore again"
                ));
                return Err(with_fix(refusal, outdated_fix(store, false, version)));
            }
            failed(format!(
                "Store {store} and the bucket's {file} could not be compared, so nothing was replaced: {why}"
            ))
        }
    };
    Err(under_a_new_name(home, store, bucket, file, refusal))
}

/// `refusal` with the one fix that loses neither the Store nor the file: the
/// file restored as a new Store, under a name that is free. No fix backs the
/// Store up first: under the file's own name that would replace the file.
pub(super) fn under_a_new_name(
    home: &Path,
    store: &str,
    bucket: &str,
    file: &str,
    refusal: SdkRefusal,
) -> SdkRefusal {
    let free = |name: &String| {
        StoreName::parse(name).is_ok()
            && std::fs::symlink_metadata(paths::store_dir(home, name)).is_err()
    };
    let more = (2..10).map(|n| format!("{store}-restored-{n}"));
    let name = std::iter::once(format!("{store}-restored"))
        .chain(more)
        .find(free);
    match name {
        Some(name) => with_fix(
            refusal,
            format!("layerfs backup restore {bucket} {file} {name}"),
        ),
        None => refusal,
    }
}

/// What the restore would do, in words: the first few losses, then how many
/// more. A run of the same kind says its verb once.
fn in_words(losses: &Losses) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut said = "";
    for lost in &losses.first {
        let (verb, what) = words_of(lost);
        words.push(match verb == said {
            true => what,
            false => format!("{verb} {what}"),
        });
        said = verb;
    }
    let more = losses.count - words.len() as u64;
    if more > 0 {
        words.push(format!("and {more} more"));
    }
    words.join(", ")
}

fn words_of(lost: &Lost) -> (&'static str, String) {
    let removed = |what: String, collected: bool| match collected {
        true => format!("{what} (the Store may have removed it)"),
        false => what,
    };
    match lost {
        Lost::Project { project } => ("lose", format!("project {project}")),
        Lost::Branch { project, branch } => {
            ("lose", format!("Branch {branch} of project {project}"))
        }
        Lost::Commits { project, branch } => (
            "lose",
            format!("Commits of Branch {branch} of project {project}"),
        ),
        Lost::ProjectRemoval { project, collected } => (
            "bring back",
            removed(format!("project {project}"), *collected),
        ),
        Lost::BranchRemoval {
            project,
            branch,
            collected,
        } => (
            "bring back",
            removed(format!("Branch {branch} of project {project}"), *collected),
        ),
        Lost::HiddenPaths { project, count: 1 } => {
            ("show again", format!("a path hidden in project {project}"))
        }
        Lost::HiddenPaths { project, count } => (
            "show again",
            format!("{count} paths hidden in project {project}"),
        ),
    }
}
