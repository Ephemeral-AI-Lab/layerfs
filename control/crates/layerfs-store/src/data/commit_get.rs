//! The Commit lookup request and projection shared by both Store routes.
#[cfg(unix)]
use crate::admin::route::methods::{next_fields, on_project, StoreOp};
use layerfs_home::reply::{events::Events, outcome::Outcome};
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

/// `commit.get(project, commit?, { branch, attempt })`.
#[derive(Clone, Debug, Default)]
pub struct CommitGet {
    /// The project.
    pub project: String,
    /// The Commit's id, or a prefix of 8 or more of its characters.
    pub commit: Option<String>,
    /// A full attempt key in place of the Commit id.
    pub attempt: Option<String>,
    /// A Branch whose history must hold it.
    pub branch: Option<String>,
}

/// A Commit row as the call answers it: its time as a date.
pub(super) fn row(value: &SdkValue) -> SdkValue {
    let SdkValue::Map(fields) = value else {
        return value.clone();
    };
    let field = |(key, value): &(String, SdkValue)| match (key.as_str(), value) {
        ("createdMs", SdkValue::Int(ms)) => (
            "created_at".to_owned(),
            SdkValue::text(layerfs_home::reply::time::iso(*ms)),
        ),
        ("createdMs", _) => ("created_at".to_owned(), SdkValue::Null),
        _ => (key.clone(), value.clone()),
    };
    SdkValue::Map(fields.iter().map(field).collect())
}

/// `commit.get`: one Commit of the project, by id, prefix or attempt, resolved
/// by the Store in one call.
pub fn get(home: &Path, events: &mut Events<'_>, request: &CommitGet) -> Outcome {
    #[cfg(windows)]
    let value = {
        let _ = events;
        let project = layerfs_home::names::ProjectRef::parse(&request.project)?;
        crate::backend::sqlite::get_commit(
            home,
            &project,
            request.commit.as_deref(),
            request.attempt.as_deref(),
            request.branch.as_deref(),
        )?
    };
    #[cfg(unix)]
    let value = on_project(home, events, &request.project, StoreOp::GetCommit(request))
        .map_err(next_fields)?;
    Ok(cut_overwritten(row(&value)))
}

/// A Commit's `overwritten` paths as an answer shows them: the first 20,
/// and `overwrittenCount` (every decision the Commit made) only when the
/// list was cut, by the 20 or by the Store's own byte window.
fn cut_overwritten(value: SdkValue) -> SdkValue {
    let paths = match value.get("overwritten") {
        Some(SdkValue::List(paths)) => paths.clone(),
        _ => return value,
    };
    let total = (value.get_int("overwrittenCount"))
        .map_or(0, |count| usize::try_from(count).unwrap_or(usize::MAX));
    let SdkValue::Map(mut fields) = value else {
        return value;
    };
    let (paths, count) = layerfs_home::reply::values::shown(paths, total, false);
    for (key, value) in fields.iter_mut() {
        match key.as_str() {
            "overwritten" => *value = paths.clone(),
            "overwrittenCount" => *value = count.clone(),
            _ => {}
        }
    }
    SdkValue::Map(fields)
}
