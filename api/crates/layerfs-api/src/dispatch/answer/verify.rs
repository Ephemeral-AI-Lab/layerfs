//! The same verification shape is returned by every front end.
use crate::dispatch::{Context, Form};
use layerfs_home::reply::outcome::Outcome;

pub(crate) const STORE: Form = Form::of(
    &[
        "store",
        "engine",
        "status",
        "scanned",
        "layers",
        "problems",
        "problems_count",
    ],
    &[],
    &[
        "store",
        "engine",
        "status",
        "scanned",
        "layers",
        "problems",
        "problems_count",
    ],
)
.made();

pub(crate) const PROJECT: Form = Form::of(
    &[
        "store",
        "project",
        "engine",
        "status",
        "scanned",
        "layers",
        "problems",
        "problems_count",
    ],
    &[],
    &[
        "store",
        "project",
        "engine",
        "status",
        "scanned",
        "layers",
        "problems",
        "problems_count",
    ],
)
.made();

pub(crate) fn run(context: &mut Context<'_>, store: &str, project: Option<&str>) -> Outcome {
    let cancel = context.cancel.clone();
    let (home, events) = context.parts();
    layerfs_home::cancel::with_current(|flag| {
        layerfs_store::admin::verify::verify(
            home,
            store,
            project,
            cancel.as_deref().unwrap_or(flag),
            events,
        )
    })
}
