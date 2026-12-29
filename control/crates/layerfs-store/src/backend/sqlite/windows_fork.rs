//! Dispatch one fork through the common history and reference resolver.
use super::{project, Local};
use layerfs_home::{
    names::ProjectRef,
    reply::outcome::{refused, Outcome},
};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_store_service::{methods, OpenRefusal, StoreService};
use std::path::Path;

/// Fork from main or the selected Branch or Commit of this project.
pub fn fork(
    home: &Path,
    project: &ProjectRef,
    name: &str,
    from: Option<&str>,
    at: Option<&str>,
) -> Outcome {
    let local = Local::open(home, &project.store)?;
    project::verify(home, project, &local)?;
    // The direct service creates no template for a history-only call.
    let template = local.file.with_file_name("unused-fork-overlay.sqlite");
    let service = StoreService::open_direct(&local.file, &local.binding, local.cursor, &template)
        .map_err(|error| match error {
        OpenRefusal::Busy(_) => refused("Busy", "local Store is in use"),
        OpenRefusal::Missing(_) => refused("NotFound", "local Store is missing"),
        OpenRefusal::Outdated(_) | OpenRefusal::Unsupported(_) => {
            refused("Unsupported", "local Store is incompatible")
        }
        OpenRefusal::Failed(_) => refused("Unavailable", "local Store open failed"),
    })?;
    let mut args = SdkValue::map([
        ("project", SdkValue::text(project.project.as_str())),
        ("name", SdkValue::text(name)),
    ]);
    for (key, value) in [("from", from), ("at", at)] {
        if let Some(v) = value {
            args = layerfs_home::disk::with_field(args, key, SdkValue::text(v));
        }
    }
    let answer = methods::call(
        &service,
        &SdkCall {
            method: "branch.fork".to_owned(),
            args,
        },
    );
    let close = service.close();
    let result = answer?;
    close.map_err(|_| {
        refused(
            "Unresolved",
            "the Branch was created but the Store did not close cleanly",
        )
    })?;
    let take = |k| result.get(k).cloned().unwrap_or_default();
    Ok(SdkValue::map([
        ("commit", take("commit")),
        ("outcome", SdkValue::text("forked")),
        ("branch", take("branch")),
        ("base", take("base")),
        ("root", take("root")),
    ]))
}
